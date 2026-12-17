import { useState, useEffect, useCallback, useRef, type RefObject } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type {
  TransferReceipt,
  ReceiptPage,
  StagingRecoveryFoundEvent,
  AppSettings,
  RetryInboxRequest,
} from "../types";
import { mergeReceipts, isTransferReceipt, isStagingRecoveryEvent } from "../lib/receipts";
import { logger } from "../lib/logger";
import type { IncomingBridge } from "./useIncomingFiles";
import { toErrorMsg } from "../lib/toErrorMsg";

const RECEIPT_PAGE_LIMIT = 50;

/** Per-path in-flight recovery operation kind (TD-UI-06 shared op state). */
export type StagingOpKind = "recovering" | "discarding";

/** Per-path in-flight op state, keyed by the full backend staging path. */
export type StagingOps = Record<string, StagingOpKind>;

/** Per-path error message from the last settled recover/discard operation. */
export type StagingOpErrors = Record<string, string>;

export interface UseReceiptsOptions {
  settings: AppSettings;
  incomingBridgeRef?: RefObject<IncomingBridge | null>;
}

export interface UseReceiptsResult {
  receipts: TransferReceipt[];
  beginFrontendDrain: () => Promise<void>;
  cancelFrontendDrain: () => void;
  stagingDirs: StagingRecoveryFoundEvent | null;
  /**
   * TD-UI-06: per-path in-flight recover/discard ops. Owned HERE, not in the
   * Review dialog, so closing the dialog (Done/Escape/backdrop) never
   * destroys it while the backend operation is still running — reopening
   * Review shows the retained pending state.
   */
  stagingOps: StagingOps;
  /** Retained per-path errors from settled ops; cleared on the next retry. */
  stagingOpErrors: StagingOpErrors;
  recoverStaging: (path: string) => Promise<void>;
  discardStaging: (path: string) => Promise<void>;
  /** Clears a path's retained error (e.g. when opening the discard confirm). */
  clearStagingOpError: (path: string) => void;
  retryInbox: (req: RetryInboxRequest) => Promise<void>;
  showInFolder: (path: string) => Promise<void>;
}

/**
 * TD-05: Subscribes to transfer-receipt events from the backend, replays
 * missed receipts on mount/focus (paginated via sinceSeq cursor), and
 * exposes recovery/show-in-folder actions.
 *
 * Contract (docs/td05-receipt-contract.md):
 * - `transfer-receipt` event fires for every new receipt (saved/failed/salvaged).
 * - `get_recent_receipts(sinceSeq, limit)` pages through history; hasMore
 *   forces the client to keep paging until backlog is drained.
 * - `staging-recovery-found` fires at startup for preserved staging dirs.
 */
export function useReceipts({ settings, incomingBridgeRef }: UseReceiptsOptions): UseReceiptsResult {
  const [receipts, setReceipts] = useState<TransferReceipt[]>([]);
  const receiptsRef = useRef<TransferReceipt[]>([]);
  useEffect(() => {
    receiptsRef.current = receipts;
  }, [receipts]);
  const [stagingDirs, setStagingDirs] = useState<StagingRecoveryFoundEvent | null>(null);
  const [stagingOps, setStagingOps] = useState<StagingOps>({});
  const [stagingOpErrors, setStagingOpErrors] = useState<StagingOpErrors>({});
  const drainingRef = useRef(false);
  const retryInFlightRef = useRef(new Set<Promise<void>>());
  const mountedRef = useRef(true);
  const highestSeqRef = useRef(0);
  // R3 (TAILDROP-TERMINAL-REWORK-1511): serial "generation" for replay
  // completions. Two overlapping replays (mount + focus, or two rapid focus
  // events) can resolve OUT OF ORDER: the OLDER replay may finish last and
  // carry a retention window the NEWER replay already pruned. Every replay
  // stamps itself with the newest generation at start; only the replay whose
  // generation still matches at completion may touch receipts or the cursor.
  const replayGenerationRef = useRef(0);
  // Track live `transfer-receipt` events that arrive while each replay is in
  // flight, keyed by replay generation. When a replay reconciles a full
  // retained snapshot (either `reset: true` or `initialSinceSeq === 0`), only
  // mid-replay live receipts beyond `sinceSeq` are preserved alongside `allNew`
  // — pre-replay expired receipts are cleanly pruned even when `sinceSeq === 0`.
  const activeReplayLiveRef = useRef(new Map<number, TransferReceipt[]>());
  // Synchronous source of truth for the one-op-per-path dispatch guard
  // (TD-UI-06). Maps a staging path to its in-flight promise so racing
  // callers — double-clicks, Review close/reopen, TransferHistory — JOIN the
  // existing operation instead of dispatching a second backend request.
  const stagingInFlightRef = useRef(new Map<string, Promise<void>>());
  const stagingScanGenRef = useRef(0);
  // Retain operated paths even after removal: unversioned startup events
  // cannot revive them. Only a fresh authoritative scan may do that.
  const stagingOpEpochRef = useRef(new Map<string, number>());

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      ++stagingScanGenRef.current;
      ++replayGenerationRef.current;
    };
  }, []);

  /** Page through the receipt store until hasMore is false. */
  const replayReceipts = useCallback(async () => {
    // R3: stamp THIS replay as the newest request. Any older in-flight
    // replay that completes later is discarded (see the completion guard) so
    // it can neither resurrect pruned rows nor regress highestSeqRef.
    const generation = ++replayGenerationRef.current;
    const liveDuringReplay: TransferReceipt[] = [];
    activeReplayLiveRef.current.set(generation, liveDuringReplay);
    try {
      const initialSinceSeq = highestSeqRef.current;
      let sinceSeq = initialSinceSeq;
      let allNew: TransferReceipt[] = [];
      // A5: the reset indication accumulates across EVERY page of one replay
      // — with a stale cursor, only the first page(s) report reset:true (the
      // cursor lands inside retained history on later pages). Reconcile once
      // pagination finishes, or previously-displayed expired receipts and
      // their obsolete recovery actions outlive the prune.
      let resetSeen = false;
      let hasMore = true;

      while (hasMore) {
        const page = await invoke<ReceiptPage>("get_recent_receipts", {
          sinceSeq,
          limit: RECEIPT_PAGE_LIMIT,
        });
        allNew = allNew.concat(page.receipts);
        resetSeen = resetSeen || page.reset;
        hasMore = page.hasMore;
        sinceSeq = page.nextSinceSeq;
      }

      if (!mountedRef.current) return; // never update state after unmount
      if (generation !== replayGenerationRef.current) return; // superseded — never touch state or cursor
      highestSeqRef.current = sinceSeq;
      if (resetSeen || initialSinceSeq === 0) {
        // Cursor predated retained history OR started from 0 (full authoritative
        // snapshot of retained history) — replace receipts with `allNew`,
        // preserving only live receipts that arrived while this replay was
        // paging (seq beyond the final cursor).
        const live = liveDuringReplay.filter((r) => r.seq > sinceSeq);
        setReceipts(
          mergeReceipts(live, {
            receipts: allNew,
            nextSinceSeq: sinceSeq,
            hasMore: false,
            reset: true,
          }),
        );
      } else if (allNew.length > 0) {
        setReceipts((prev) =>
          mergeReceipts(prev, {
            receipts: allNew,
            nextSinceSeq: sinceSeq,
            hasMore: false,
            reset: false,
          }),
        );
      }
    } catch (e) {
      logger.warn("useReceipts", "replay failed:", toErrorMsg(e));
    } finally {
      activeReplayLiveRef.current.delete(generation);
    }
  }, []);

  /** Mount/focus scans never overwrite newer events or operated paths. */
  const refreshStagingScan = useCallback(async () => {
    const generation = ++stagingScanGenRef.current;
    const epochs = new Map(stagingOpEpochRef.current);
    const busyPaths = new Set(stagingInFlightRef.current.keys());
    try {
      const result = await invoke<StagingRecoveryFoundEvent>("staging_recovery_scan");
      if (!isStagingRecoveryEvent(result)) throw new Error("Invalid staging recovery scan result");
      if (!mountedRef.current || generation !== stagingScanGenRef.current) return;
      const protectedPath = (path: string) => busyPaths.has(path) || stagingInFlightRef.current.has(path) ||
        epochs.get(path) !== stagingOpEpochRef.current.get(path);
      setStagingDirs((prev) => {
        const dirs = [
          ...result.dirs.filter((dir) => !protectedPath(dir.path)),
          ...(prev?.dirs ?? []).filter((dir) => protectedPath(dir.path)),
        ];
        return dirs.length > 0 ? { dirs } : null;
      });
    } catch (e) {
      logger.debug("useReceipts", "staging scan failed:", toErrorMsg(e));
    }
  }, []);

  // Listen for real-time receipt events
  useEffect(() => {
    const unlistenReceipt = listen<unknown>("transfer-receipt", (event) => {
      if (!mountedRef.current) return;
      if (!isTransferReceipt(event.payload)) {
        logger.warn("useReceipts", "invalid receipt event payload");
        return;
      }
      const receipt = event.payload;
      for (const bucket of activeReplayLiveRef.current.values()) {
        bucket.push(receipt);
      }
      setReceipts((prev) => mergeReceipts(prev, {
        receipts: [receipt], nextSinceSeq: receipt.seq, hasMore: false, reset: false,
      }));
    });

    const unlistenStaging = listen<unknown>("staging-recovery-found", (event) => {
      if (!mountedRef.current) return;
      if (isStagingRecoveryEvent(event.payload)) {
        ++stagingScanGenRef.current;
        const payload = event.payload;
        setStagingDirs((prev) => {
          const dirs = [
            ...payload.dirs.filter((dir) => !stagingOpEpochRef.current.has(dir.path)),
            ...(prev?.dirs ?? []).filter((dir) => stagingOpEpochRef.current.has(dir.path)),
          ];
          return dirs.length > 0 ? { dirs } : null;
        });
      }
    });

    return () => {
      unlistenReceipt.then((fn) => fn()).catch(() => {});
      unlistenStaging.then((fn) => fn()).catch(() => {});
    };
  }, []);

  // Replay on mount and on window focus/visibility
  useEffect(() => {
    void replayReceipts();

    // Check for preserved staging dirs at startup
    void refreshStagingScan();

    const handleVisible = () => {
      if (document.hidden) return;
      // A3 fallback: reconcile preserved staging on refocus, not only at
      // mount — a group preserved by a failed poll while minimized appears
      // immediately when the window regains visibility.
      void replayReceipts();
      void refreshStagingScan();
    };
    document.addEventListener("visibilitychange", handleVisible);

    let disposed = false;
    let unlistenFocus: (() => void) | undefined;
    getCurrentWindow()
      .onFocusChanged(({ payload: focused }: { payload: boolean }) => {
        if (focused && !disposed) {
          void replayReceipts();
          void refreshStagingScan();
        }
      })
      .then((fn: () => void) => {
        if (disposed) fn();
        else unlistenFocus = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      document.removeEventListener("visibilitychange", handleVisible);
      unlistenFocus?.();
    };
  }, [replayReceipts, refreshStagingScan]);

  const clearStagingOpError = useCallback((path: string) => {
    setStagingOpErrors((prev) => {
      if (!(path in prev)) return prev;
      const next = { ...prev };
      delete next[path];
      return next;
    });
  }, []);

  /**
   * Runs one staging operation under the TD-UI-06 shared in-flight guard:
   * a path that already has a Recover or Discard in flight can never dispatch
   * a second request — the racing caller simply awaits the existing promise.
   * Busy/error state lives in this hook, so it survives the Review dialog
   * closing while the backend operation is still unresolved, and is cleared
   * promise-scoped in `finally` when the operation settles. Failures are
   * recorded in `stagingOpErrors` (these functions never reject), so fire-
   * and-forget callers can't leak unhandled rejections.
   */
  const runStagingOp = useCallback(
    (path: string, kind: StagingOpKind, run: () => Promise<void>) => {
      const existing = stagingInFlightRef.current.get(path);
      if (existing) return existing; // synchronous guard: one op per path
      if (drainingRef.current) return Promise.resolve();

      const epoch = (stagingOpEpochRef.current.get(path) ?? 0) + 1;
      stagingOpEpochRef.current.set(path, epoch);
      ++stagingScanGenRef.current;

      clearStagingOpError(path);
      setStagingOps((prev) => ({ ...prev, [path]: kind }));

      // Queue execution after installing the synchronous dispatch guard.
      const op = Promise.resolve().then(async () => {
        let failure: string | undefined;
        try {
          await run();
        } catch (e) {
          failure = toErrorMsg(e);
        } finally {
          // Recovery can salvage some files before rejecting, or succeed
          // while leaving a nonempty group. Replay and reconcile either way.
          try {
            if (kind === "recovering") await replayReceipts();
            ++stagingScanGenRef.current;
            const result = await invoke<StagingRecoveryFoundEvent>("staging_recovery_scan");
            if (!isStagingRecoveryEvent(result)) throw new Error("Invalid staging recovery scan result");
            if (mountedRef.current && stagingOpEpochRef.current.get(path) === epoch) {
              ++stagingScanGenRef.current;
              const remainingGroup = result.dirs.find((dir) => dir.path === path);
              setStagingDirs((prev) => {
                const dirs = (prev?.dirs ?? []).flatMap((dir) =>
                  dir.path === path ? remainingGroup ? [remainingGroup] : [] : [dir],
                );
                if (remainingGroup && !dirs.some((dir) => dir.path === path)) dirs.push(remainingGroup);
                return dirs.length > 0 ? { dirs } : null;
              });
            }
          } catch (e) {
            const scanError = toErrorMsg(e);
            logger.warn("useReceipts", "staging reconciliation failed:", scanError);
            failure ??= `Couldn't refresh remaining files: ${scanError}`;
          }
          stagingInFlightRef.current.delete(path);
          if (mountedRef.current) {
            if (failure) {
              const message = failure;
              logger.error("useReceipts", `${kind} staging failed for ${path}:`, message);
              setStagingOpErrors((prev) => ({ ...prev, [path]: message }));
            }
            setStagingOps((prev) => {
              if (!(path in prev)) return prev;
              const next = { ...prev };
              delete next[path];
              return next;
            });
          }
        }
      });

      stagingInFlightRef.current.set(path, op);
      return op;
    },
    [clearStagingOpError, replayReceipts],
  );

  const recoverStaging = useCallback(
    (path: string) =>
      runStagingOp(path, "recovering", async () => {
        await invoke("recover_staging_files", { path });
      }),
    [runStagingOp],
  );

  const discardStaging = useCallback(
    (path: string) =>
      runStagingOp(path, "discarding", async () => {
        await invoke("discard_staging_dir", { path });
      }),
    [runStagingOp],
  );

  const retryInbox = useCallback((req: RetryInboxRequest) => {
    if (drainingRef.current) return Promise.resolve();
    const { receiptId, filename, landingId } = req;
    const op = (async () => {
      try {
        // Audit Bug #23: reject retries for failures already resolved by a
        // later saved receipt for the same arrival identity, and when an
        // incoming bridge is attached require the original arrival identity to
        // still be present and unsuperseded in the inbox.
        const currentReceipts = receiptsRef.current;
        const failed = currentReceipts.find((r) => r.id === receiptId);
        const expectedLandingId = landingId ?? failed?.landingId;
        if (!expectedLandingId) {
          throw new Error("Original file arrival identity is missing; use the current inbox entry");
        }
        const alreadySaved = currentReceipts.some(
          (r) =>
            r.status === "saved" &&
            (expectedLandingId
              ? r.landingId === expectedLandingId
              : failed !== undefined && r.filename === filename && r.seq > failed.seq),
        );
        if (alreadySaved) {
          throw new Error("This transfer was already saved");
        }
        const bridge = incomingBridgeRef?.current;
        if (bridge) {
          const currentIncoming = bridge.incomingFor
            ? bridge.incomingFor(filename)
            : bridge.landingIdFor
              ? { name: filename, size: 0, landingId: bridge.landingIdFor(filename) }
              : undefined;
          if (expectedLandingId) {
            if (!currentIncoming || currentIncoming.landingId !== expectedLandingId) {
              throw new Error(
                "Original file arrival is no longer in the inbox or was superseded by a newer file",
              );
            }
          }
        }
        // Use the configured save directory, not the default Downloads fallback.
        const run = () => invoke<string>("accept_file", {
          name: filename,
          saveDir: settings.saveDirectory,
          ...(expectedLandingId ? { landingId: expectedLandingId } : {}),
        });
        await (bridge ? bridge.runAccept(filename, run) : run());
        await replayReceipts();
      } catch (e) {
        logger.error("useReceipts", "retry inbox failed:", toErrorMsg(e));
        throw e;
      }
    })();
    retryInFlightRef.current.add(op);
    void op.finally(() => retryInFlightRef.current.delete(op)).catch(() => {});
    return op;
  }, [incomingBridgeRef, replayReceipts, settings.saveDirectory]);

  const showInFolder = useCallback(async (path: string) => {
    try {
      await invoke("show_in_folder", { path });
    } catch (e) {
      logger.error("useReceipts", "show in folder failed:", toErrorMsg(e));
      throw e;
    }
  }, []);

  const beginFrontendDrain = useCallback(async () => {
    drainingRef.current = true;
    await Promise.allSettled([...stagingInFlightRef.current.values(), ...retryInFlightRef.current]);
  }, []);
  const cancelFrontendDrain = useCallback(() => { drainingRef.current = false; }, []);
  return {
    beginFrontendDrain, cancelFrontendDrain,
    receipts,
    stagingDirs,
    stagingOps,
    stagingOpErrors,
    recoverStaging,
    discardStaging,
    clearStagingOpError,
    retryInbox,
    showInFolder,
  };
}
