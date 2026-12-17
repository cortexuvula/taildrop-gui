import { useState, useEffect, useCallback, useRef, type RefObject } from "react";
import type React from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Peer, TransferRecord, AppSettings } from "../types";
import { logger } from "../lib/logger";
import { toErrorMsg } from "../lib/toErrorMsg";
import { loadStored, saveStored } from "../lib/storage";
import { sanitizeTransfers } from "../lib/guards";
import { newId } from "../lib/id";
import type { IncomingBridge } from "./useIncomingFiles";

const MAX_TRANSFER_HISTORY = 200;
const isActive = (record: TransferRecord) =>
  record.status === "pending" || record.status === "sending" || record.status === "receiving";

/** Active work is never part of the completed-history budget. */
export function pruneTransferHistory(records: TransferRecord[], limit = MAX_TRANSFER_HISTORY): TransferRecord[] {
  let completed = 0;
  return records.filter((record) => isActive(record) || completed++ < limit);
}

function settleTransfer(records: TransferRecord[], outcome: TransferRecord): TransferRecord[] {
  const previous = records.find((record) => record.id === outcome.id);
  // The newly settled outcome precedes older completed entries, even when
  // it was queued behind more than the entire completed-history budget.
  return pruneTransferHistory([
    { ...previous, ...outcome },
    ...records.filter((record) => record.id !== outcome.id),
  ]);
}
/** Upper bound on simultaneous in-flight sends; extra drops queue instead of
 * firing every file at once (which saturates the daemon and the network). */
const MAX_CONCURRENT_SENDS = 3;

export interface SendErrorInfoLike {
  filename: string;
  error: string;
  direction: "sent" | "received";
}

/**
 * Bridge into useIncomingFiles so useTransfers' async accept handler can read
 * and mutate incoming state without owning it. All methods are no-ops until
 * the facade wires the concrete implementations in.
 */
export type { IncomingBridge } from "./useIncomingFiles";

export interface UseTransfersOptions {
  settingsRef: RefObject<AppSettings>;
  onSendErrorRef: RefObject<((info: SendErrorInfoLike) => void) | undefined>;
  /** Wired by the facade to incoming-state operations. */
  incomingBridgeRef: RefObject<IncomingBridge | null>;
}

export interface UseTransfersResult {
  transfers: TransferRecord[];
  /** Exposed so the facade can wire useIncomingFiles' auto-accept path. */
  setTransfers: React.Dispatch<React.SetStateAction<TransferRecord[]>>;
  sendFile: (peer: Peer, filePaths: string[]) => Promise<void>;
  acceptFile: (name: string) => Promise<string | undefined>;
  beginFrontendDrain: () => Promise<void>;
  cancelFrontendDrain: () => void;
  flushTransferPersistence: () => void;
}

/**
 * Owns transfer history state and the send/accept actions.
 *
 * - Initial state is loaded lazily via `loadStored` and SANITIZED — corrupt
 *   or non-conforming entries (e.g. a null element from a damaged
 *   localStorage) are dropped instead of white-screening the app on mount.
 * - In-flight records from a previous session are removed rather than
 *   rewritten as errors: their real outcome is unknown (the transfer may
 *   have completed after the app closed), and inventing a failure that may
 *   not have happened is worse than dropping the row.
 * - Persists debounced state to localStorage on change (pruning on quota
 *   errors).
 * - Listens for backend `transfer-progress` events and updates progress.
 */
export function useTransfers(options: UseTransfersOptions): UseTransfersResult {
  const { settingsRef, onSendErrorRef, incomingBridgeRef } = options;

  const [transfers, setTransfersState] = useState<TransferRecord[]>(() => {
    const stored = loadStored<unknown>("taildrop-transfers");
    return pruneTransferHistory(sanitizeTransfers(stored).filter((t) => !isActive(t)));
  });

  // Mutate the mirror BEFORE scheduling React work: drain may finish before
  // React runs a functional updater or commits a render.
  const transfersRef = useRef(transfers);
  const setTransfers = useCallback<React.Dispatch<React.SetStateAction<TransferRecord[]>>>((action) => {
    const next = typeof action === "function" ? action(transfersRef.current) : action;
    transfersRef.current = next;
    setTransfersState(next);
  }, []);
  const drainingRef = useRef(false);
  const pendingRef = useRef(new Set<Promise<unknown>>());
  const track = useCallback(<T,>(promise: Promise<T>): Promise<T> => {
    pendingRef.current.add(promise);
    void promise.finally(() => pendingRef.current.delete(promise)).catch(() => {});
    return promise;
  }, []);
  const beginFrontendDrain = useCallback(async () => {
    drainingRef.current = true;
    await Promise.allSettled([...pendingRef.current]);
  }, []);
  const cancelFrontendDrain = useCallback(() => { drainingRef.current = false; }, []);
  const persistenceTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const flushTransferPersistence = useCallback(() => {
    clearTimeout(persistenceTimerRef.current);
    const snapshot = transfersRef.current;
    try {
      saveStored("taildrop-transfers", snapshot);
    } catch (e) {
      if (!(e instanceof DOMException) || e.name !== "QuotaExceededError") throw e;
      const completed = snapshot.filter((record) => !isActive(record)).length;
      const pruned = pruneTransferHistory(snapshot, Math.floor(completed / 2));
      // The normal debounce logs failures, but apply/relaunch must stop if
      // the final snapshot could not be persisted.
      saveStored("taildrop-transfers", pruned);
      setTransfers(pruned);
    }
  }, [setTransfers]);

  // Lifecycle guard: send/accept callbacks settle asynchronously and must not
  // touch state after unmount.
  const mountedRef = useRef(true);
  const sendQueueRef = useRef<Array<{ run: () => Promise<void>; finish: () => void }>>([]);
  const activeSendsRef = useRef(0);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      for (const queued of sendQueueRef.current.splice(0)) queued.finish();
    };
  }, []);

  // Debounce normal writes; updater flushes the same synchronous snapshot.
  useEffect(() => {
    persistenceTimerRef.current = setTimeout(() => {
      try { flushTransferPersistence(); }
      catch (e) { logger.warn("useTransfers", "History persistence failed:", toErrorMsg(e)); }
    }, 500);
    return () => clearTimeout(persistenceTimerRef.current);
  }, [transfers, flushTransferPersistence]);

  // Listen for transfer progress events from the Rust backend.
  useEffect(() => {
    const unlistenPromise = listen<{ transferId: string; progress: number }>(
      "transfer-progress",
      (event) => {
        setTransfers((prev) =>
          prev.map((t) =>
            t.id === event.payload.transferId
              ? { ...t, progress: event.payload.progress }
              : t,
          ),
        );
      },
    );
    return () => {
      // Swallow rejections from a failed listen() or a throwing unlisten fn.
      unlistenPromise.then((fn) => fn()).catch(() => {});
    };
  }, []);

  const pumpSends = useCallback(function pump() {
    while (mountedRef.current && activeSendsRef.current < MAX_CONCURRENT_SENDS && sendQueueRef.current.length > 0) {
      const queued = sendQueueRef.current.shift()!;
      ++activeSendsRef.current;
      void queued.run().finally(() => {
        --activeSendsRef.current;
        queued.finish();
        pump();
      });
    }
  }, []);

  // Bug #2: send file paths instead of file data
  // Bug #3: send both peer.id (for localapi) and peer.hostname (for CLI)
  // Bug #10: cap transfer history
  const sendFile = useCallback(
    async (peer: Peer, filePaths: string[]) => {
      if (drainingRef.current) return;
      // Create transfer records upfront
      const records = filePaths.map((filePath) => {
        const filename = filePath.split(/[\\/]/).pop() || "file";
        const id = newId();
        return {
          record: {
            id,
            filename,
            peerName: peer.display_name,
            direction: "sent" as const,
            timestamp: Date.now(),
            status: "pending" as const,
          },
          filePath,
        };
      });
      setTransfers((prev) =>
        pruneTransferHistory([...records.map((r) => r.record), ...prev]),
      );

      const sendOne = async ({
        record,
        filePath,
      }: {
        record: TransferRecord;
        filePath: string;
      }) => {
        try {
          setTransfers((prev) => prev.map((entry) => entry.id === record.id ? { ...entry, status: "sending" } : entry));
          await invoke("send_file", {
            transferId: record.id,
            peerId: peer.id,
            peerName: peer.machine_name,
            filePath,
          });
          if (!mountedRef.current) return;
          setTransfers((prev) => settleTransfer(prev, { ...record, status: "success" }));
        } catch (e) {
          if (!mountedRef.current) return;
          const errorStr = toErrorMsg(e);
          setTransfers((prev) => settleTransfer(prev, { ...record, status: "error", error: errorStr }));
          onSendErrorRef.current?.({
            filename: record.filename,
            error: errorStr,
            direction: "sent",
          });
        }
      };

      const completion = records.map((entry) => new Promise<void>((finish) => {
        sendQueueRef.current.push({ run: () => sendOne(entry), finish });
      }));
      pumpSends();
      await track(Promise.all(completion));
    },
    [onSendErrorRef, pumpSends, track],
  );

  // Accept an incoming file.
  // Bridges into incoming state (peer-name lookup, removal, recently-accepted
  // mark, refresh) via incomingBridgeRef so this hook needn't own the incoming
  // list or its poller.
  const acceptFile = useCallback((name: string) => {
    if (drainingRef.current) return Promise.resolve(undefined);
    return track((async () => {
      const bridge = incomingBridgeRef.current;
      const run = async () => {
        const id = newId();
        const record: TransferRecord = {
          id, receiveId: id, filename: name, peerName: bridge?.peerNameFor(name) ?? "incoming",
          direction: "received", timestamp: Date.now(), status: "receiving",
        };
        const landingId = bridge?.landingIdFor?.(name);
        setTransfers((prev) => pruneTransferHistory([record, ...prev]));
        try {
          const savedPath = await invoke<string>("accept_file", {
            name,
            saveDir: settingsRef.current.saveDirectory,
            receiveId: id,
            ...(landingId ? { landingId } : {}),
          });
          if (mountedRef.current) setTransfers((prev) => settleTransfer(prev, { ...record, status: "success", savedPath }));
          return savedPath;
        } catch (e) {
          if (mountedRef.current) {
            const error = toErrorMsg(e);
            setTransfers((prev) => settleTransfer(prev, { ...record, status: "error", error }));
            onSendErrorRef.current?.({ filename: name, error, direction: "received" });
          }
          throw e;
        }
      };
      try {
        const savedPath = await (bridge ? bridge.runAccept(name, run) : run());
        if (mountedRef.current) await bridge?.refreshIncoming();
        return savedPath;
      } catch {
        // Manual receive errors are already presented in history and the toast.
        return undefined;
      }
    })());
  }, [incomingBridgeRef, onSendErrorRef, settingsRef, track]);

  return { transfers, setTransfers, sendFile, acceptFile, beginFrontendDrain, cancelFrontendDrain, flushTransferPersistence };
}
