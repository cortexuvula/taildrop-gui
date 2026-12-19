import { useState, useEffect, useCallback, useRef, type RefObject } from "react";
import type React from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Peer, TransferRecord, AppSettings, SendProgressEvent } from "../types";
import { logger } from "../lib/logger";
import { toErrorMsg } from "../lib/toErrorMsg";
import { loadStored, saveStored } from "../lib/storage";
import { sanitizeTransfers } from "../lib/guards";
import { newId } from "../lib/id";
import type { IncomingBridge } from "./useIncomingFiles";

const MAX_TRANSFER_HISTORY = 200;
export const MAX_SEND_ATTEMPTS = 3;
const SEND_RETRY_BASE_DELAYS_MS = [1_500, 4_000] as const;

const isActive = (record: TransferRecord) =>
  record.status === "pending" || record.status === "sending" || record.status === "receiving";

/** Sanitize optional persisted send/progress fields loaded from localStorage. */
function sanitizeTransferFields(record: TransferRecord): TransferRecord {
  const clean: TransferRecord = {
    id: record.id,
    filename: record.filename,
    peerName: record.peerName,
    direction: record.direction,
    timestamp: record.timestamp,
    status: record.status,
  };
  if (typeof record.error === "string") clean.error = record.error;
  if (typeof record.progress === "number" && Number.isFinite(record.progress)) clean.progress = record.progress;
  if (typeof record.bytesSent === "number" && Number.isFinite(record.bytesSent) && record.bytesSent >= 0) {
    clean.bytesSent = record.bytesSent;
  }
  if (typeof record.totalBytes === "number" && Number.isFinite(record.totalBytes) && record.totalBytes >= 0) {
    clean.totalBytes = record.totalBytes;
  }
  if (typeof record.filePath === "string" && record.filePath.length > 0) clean.filePath = record.filePath;
  if (typeof record.peerId === "string" && record.peerId.length > 0) clean.peerId = record.peerId;
  if (typeof record.peerMachineName === "string" && record.peerMachineName.length > 0) {
    clean.peerMachineName = record.peerMachineName;
  }
  if (typeof record.attempt === "number" && Number.isFinite(record.attempt) && record.attempt >= 1) {
    clean.attempt = Math.trunc(record.attempt);
  }
  if (typeof record.maxAttempts === "number" && Number.isFinite(record.maxAttempts) && record.maxAttempts >= 1) {
    clean.maxAttempts = Math.trunc(record.maxAttempts);
  }
  if (typeof record.receiveId === "string" && record.receiveId.length > 0) clean.receiveId = record.receiveId;
  if (typeof record.savedPath === "string" && record.savedPath.length > 0) clean.savedPath = record.savedPath;
  return clean;
}

const PERMANENT_SEND_ERROR_RE =
  /permission denied|access denied|eacces|eperm|no such file|file not found|enoent|disk full|no space left|insufficient disk space|enospc|cancelled|canceled|update is waiting|source file modified|is a directory|not a regular file|invalid path/i;

const TRANSIENT_SEND_ERROR_RE =
  /timeout|timed out|etimedout|connection reset|econnreset|connection refused|econnrefused|connection closed|broken pipe|epipe|unreachable|network|temporarily unavailable|eagain|ewouldblock|unexpected eof|\beof\b|socket closed|peer offline|derp|stall|\b502\b|\b503\b|\b504\b|\b429\b|try again|i\/o error/i;

/** Classify outbound send errors that benefit from automatic jittered retry. */
export function isTransientSendError(errorMsg: string): boolean {
  if (!errorMsg || PERMANENT_SEND_ERROR_RE.test(errorMsg)) return false;
  return TRANSIENT_SEND_ERROR_RE.test(errorMsg);
}

function jitteredRetryDelayMs(attemptIndex: number): number {
  const base = SEND_RETRY_BASE_DELAYS_MS[Math.min(attemptIndex, SEND_RETRY_BASE_DELAYS_MS.length - 1)];
  const factor = 0.8 + Math.random() * 0.4;
  return Math.max(250, Math.round(base * factor));
}

function sanitizeSendProgress(raw: unknown): SendProgressEvent | null {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  if (typeof obj.transferId !== "string" || obj.transferId.length === 0) return null;
  const bytesSent = typeof obj.bytesSent === "number" && Number.isFinite(obj.bytesSent) && obj.bytesSent >= 0
    ? obj.bytesSent
    : undefined;
  const totalBytes = typeof obj.totalBytes === "number" && Number.isFinite(obj.totalBytes) && obj.totalBytes >= 0
    ? obj.totalBytes
    : undefined;
  const rawProgress = typeof obj.progress === "number" && Number.isFinite(obj.progress)
    ? obj.progress
    : bytesSent !== undefined && totalBytes !== undefined && totalBytes > 0
      ? (bytesSent / totalBytes) * 100
      : undefined;
  if (bytesSent === undefined || totalBytes === undefined || rawProgress === undefined) return null;
  return {
    transferId: obj.transferId,
    bytesSent,
    totalBytes,
    progress: Math.max(0, Math.min(100, Math.round(rawProgress))),
  };
}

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
  retrySend: (id: string) => Promise<void>;
  cancelSend: (id: string) => Promise<void>;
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
 * - Failed/cancelled outbound records retain `filePath` and `peerId` so they
 *   can be retried with one click even across reloads.
 * - Persists debounced state to localStorage on change (pruning on quota
 *   errors).
 * - Listens for real `send-progress` events (preferred over legacy simulated
 *   `transfer-progress` events).
 */
export function useTransfers(options: UseTransfersOptions): UseTransfersResult {
  const { settingsRef, onSendErrorRef, incomingBridgeRef } = options;

  const [transfers, setTransfersState] = useState<TransferRecord[]>(() => {
    const stored = loadStored<unknown>("taildrop-transfers");
    return pruneTransferHistory(
      sanitizeTransfers(stored)
        .filter((t) => !isActive(t))
        .map(sanitizeTransferFields),
    );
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
  const sendQueueRef = useRef<Array<{ id: string; token: number; run: () => Promise<void>; finish: () => void }>>([]);
  const activeSendsRef = useRef(0);
  const cancelledSendsRef = useRef(new Set<string>());
  const runTokenRef = useRef(new Map<string, number>());
  const retryWaitCancelsRef = useRef(new Map<string, { token: number; wake: () => void }>());
  const realProgressIdsRef = useRef(new Set<string>());

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      for (const entry of retryWaitCancelsRef.current.values()) entry.wake();
      retryWaitCancelsRef.current.clear();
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

  // Listen for real byte-level `send-progress` events and fallback legacy
  // `transfer-progress` events from the Rust backend.
  useEffect(() => {
    const unlistenSendProgress = listen<unknown>("send-progress", (event) => {
      const parsed = sanitizeSendProgress(event.payload);
      if (!parsed) return;
      if (
        cancelledSendsRef.current.has(parsed.transferId) ||
        retryWaitCancelsRef.current.has(parsed.transferId)
      ) {
        return;
      }
      realProgressIdsRef.current.add(parsed.transferId);
      setTransfers((prev) =>
        prev.map((t) =>
          t.id === parsed.transferId && isActive(t)
            ? {
                ...t,
                progress: parsed.progress,
                bytesSent: parsed.bytesSent,
                totalBytes: parsed.totalBytes,
              }
            : t,
        ),
      );
    });
    const unlistenLegacyProgress = listen<{ transferId: string; progress: number }>(
      "transfer-progress",
      (event) => {
        const payload = event.payload;
        if (
          !payload ||
          typeof payload.transferId !== "string" ||
          typeof payload.progress !== "number" ||
          !Number.isFinite(payload.progress)
        ) {
          return;
        }
        if (
          cancelledSendsRef.current.has(payload.transferId) ||
          retryWaitCancelsRef.current.has(payload.transferId)
        ) {
          return;
        }
        // Prefer real byte-level `send-progress` over simulated stepped jumps.
        if (realProgressIdsRef.current.has(payload.transferId)) return;
        setTransfers((prev) =>
          prev.map((t) =>
            t.id === payload.transferId && isActive(t)
              ? { ...t, progress: Math.max(0, Math.min(100, payload.progress)) }
              : t,
          ),
        );
      },
    );
    return () => {
      // Swallow rejections from a failed listen() or a throwing unlisten fn.
      unlistenSendProgress.then((fn) => fn()).catch(() => {});
      unlistenLegacyProgress.then((fn) => fn()).catch(() => {});
    };
  }, [setTransfers]);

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

  const waitForRetry = useCallback((transferId: string, token: number, delayMs: number): Promise<void> => {
    return new Promise<void>((resolve) => {
      const wake = () => {
        clearTimeout(timer);
        if (retryWaitCancelsRef.current.get(transferId)?.token === token) {
          retryWaitCancelsRef.current.delete(transferId);
        }
        resolve();
      };
      const timer = setTimeout(wake, delayMs);
      retryWaitCancelsRef.current.set(transferId, { token, wake });
    });
  }, []);

  const executeSend = useCallback(
    async ({
      record,
      filePath,
      peerId,
      peerMachineName,
      token,
    }: {
      record: TransferRecord;
      filePath: string;
      peerId: string;
      peerMachineName: string;
      token: number;
    }) => {
      const isSuperseded = () =>
        !mountedRef.current || runTokenRef.current.get(record.id) !== token;

      for (let attempt = 1; attempt <= MAX_SEND_ATTEMPTS; attempt++) {
        if (isSuperseded()) return;
        if (cancelledSendsRef.current.has(record.id)) {
          realProgressIdsRef.current.delete(record.id);
          setTransfers((prev) =>
            settleTransfer(prev, {
              ...record,
              status: "cancelled",
              error: undefined,
            }),
          );
          return;
        }
        setTransfers((prev) =>
          prev.map((entry) =>
            entry.id === record.id
              ? {
                  ...entry,
                  status: "sending",
                  error: undefined,
                  attempt,
                  maxAttempts: MAX_SEND_ATTEMPTS,
                }
              : entry,
          ),
        );
        try {
          await invoke("send_file", {
            transferId: record.id,
            peerId,
            peerName: peerMachineName,
            filePath,
          });
          if (isSuperseded()) return;
          realProgressIdsRef.current.delete(record.id);
          if (cancelledSendsRef.current.has(record.id)) {
            setTransfers((prev) =>
              settleTransfer(prev, {
                ...record,
                status: "cancelled",
                error: undefined,
              }),
            );
            return;
          }
          setTransfers((prev) =>
            settleTransfer(prev, {
              ...record,
              status: "success",
              progress: 100,
              error: undefined,
              attempt,
              maxAttempts: MAX_SEND_ATTEMPTS,
            }),
          );
          return;
        } catch (e) {
          if (isSuperseded()) return;
          if (cancelledSendsRef.current.has(record.id)) {
            realProgressIdsRef.current.delete(record.id);
            setTransfers((prev) =>
              settleTransfer(prev, {
                ...record,
                status: "cancelled",
                error: undefined,
              }),
            );
            return;
          }
          const errorStr = toErrorMsg(e);
          const shouldRetry =
            attempt < MAX_SEND_ATTEMPTS &&
            !drainingRef.current &&
            isTransientSendError(errorStr);
          if (shouldRetry) {
            realProgressIdsRef.current.delete(record.id);
            const delayMs = jitteredRetryDelayMs(attempt - 1);
            logger.debug(
              "useTransfers",
              `Transient send error on ${record.filename} (attempt ${attempt}/${MAX_SEND_ATTEMPTS}), retrying in ${delayMs}ms:`,
              errorStr,
            );
            setTransfers((prev) =>
              prev.map((entry) =>
                entry.id === record.id
                  ? {
                      ...entry,
                      status: "sending",
                      progress: 0,
                      bytesSent: undefined,
                      totalBytes: undefined,
                      attempt: attempt + 1,
                      maxAttempts: MAX_SEND_ATTEMPTS,
                    }
                  : entry,
              ),
            );
            await waitForRetry(record.id, token, delayMs);
            if (isSuperseded()) return;
            continue;
          }
          realProgressIdsRef.current.delete(record.id);
          setTransfers((prev) =>
            settleTransfer(prev, {
              ...record,
              status: "error",
              error: errorStr,
              attempt,
              maxAttempts: MAX_SEND_ATTEMPTS,
            }),
          );
          onSendErrorRef.current?.({
            filename: record.filename,
            error: errorStr,
            direction: "sent",
          });
          return;
        }
      }
    },
    [onSendErrorRef, setTransfers, waitForRetry],
  );

  // Bug #2: send file paths instead of file data
  // Bug #3: send both peer.id (for localapi) and peer.hostname (for CLI)
  // Bug #10: cap transfer history
  const sendFile = useCallback(
    async (peer: Peer, filePaths: string[]) => {
      if (drainingRef.current) return;
      // Create transfer records upfront, persisting filePath/peerId for one-click Retry.
      const records = filePaths.map((filePath) => {
        const filename = filePath.split(/[\\/]/).pop() || "file";
        const id = newId();
        const token = (runTokenRef.current.get(id) ?? 0) + 1;
        runTokenRef.current.set(id, token);
        return {
          record: {
            id,
            filename,
            peerName: peer.display_name,
            peerId: peer.id,
            peerMachineName: peer.machine_name,
            filePath,
            direction: "sent" as const,
            timestamp: Date.now(),
            status: "pending" as const,
          },
          filePath,
          peerId: peer.id,
          peerMachineName: peer.machine_name,
          token,
        };
      });
      setTransfers((prev) =>
        pruneTransferHistory([...records.map((r) => r.record), ...prev]),
      );

      const completion = records.map(
        (entry) =>
          new Promise<void>((finish) => {
            sendQueueRef.current.push({
              id: entry.record.id,
              token: entry.token,
              run: () => executeSend(entry),
              finish,
            });
          }),
      );
      pumpSends();
      await track(Promise.all(completion));
    },
    [executeSend, pumpSends, setTransfers, track],
  );

  /** Retry a failed or cancelled outbound send using its persisted filePath and peerId. */
  const retrySend = useCallback(
    async (id: string) => {
      if (drainingRef.current) return;
      const existing = transfersRef.current.find((t) => t.id === id);
      if (
        !existing ||
        existing.direction !== "sent" ||
        (existing.status !== "error" && existing.status !== "cancelled") ||
        !existing.filePath ||
        !existing.peerId
      ) {
        return;
      }
      const token = (runTokenRef.current.get(id) ?? 0) + 1;
      runTokenRef.current.set(id, token);
      cancelledSendsRef.current.delete(id);
      realProgressIdsRef.current.delete(id);
      const retryRecord: TransferRecord = {
        ...existing,
        status: "pending",
        error: undefined,
        progress: 0,
        bytesSent: undefined,
        totalBytes: undefined,
        attempt: 1,
        maxAttempts: MAX_SEND_ATTEMPTS,
        timestamp: Date.now(),
      };
      setTransfers((prev) =>
        pruneTransferHistory([retryRecord, ...prev.filter((t) => t.id !== id)]),
      );

      const completion = new Promise<void>((finish) => {
        sendQueueRef.current.push({
          id: retryRecord.id,
          token,
          run: () =>
            executeSend({
              record: retryRecord,
              filePath: existing.filePath!,
              peerId: existing.peerId!,
              peerMachineName: existing.peerMachineName ?? existing.peerName,
              token,
            }),
          finish,
        });
      });
      pumpSends();
      await track(completion);
    },
    [executeSend, pumpSends, setTransfers, track],
  );

  /** Cancel a queued, active, or retrying outbound send (gracefully handles older backends). */
  const cancelSend = useCallback(
    async (id: string) => {
      cancelledSendsRef.current.add(id);
      realProgressIdsRef.current.delete(id);

      // Dequeue immediately if still waiting for a concurrency slot.
      const queueIdx = sendQueueRef.current.findIndex((entry) => entry.id === id);
      if (queueIdx >= 0) {
        const [removed] = sendQueueRef.current.splice(queueIdx, 1);
        removed.finish();
      }

      // Abort any pending automatic-retry backoff timer immediately.
      retryWaitCancelsRef.current.get(id)?.wake();

      const existing = transfersRef.current.find((t) => t.id === id);
      if (existing && isActive(existing)) {
        setTransfers((prev) =>
          settleTransfer(prev, {
            ...existing,
            status: "cancelled",
            error: undefined,
          }),
        );
      }

      try {
        await invoke("cancel_send", { transferId: id });
      } catch (e) {
        logger.debug("useTransfers", "cancel_send unsupported or failed:", toErrorMsg(e));
      }
    },
    [setTransfers],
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
  }, [incomingBridgeRef, onSendErrorRef, settingsRef, setTransfers, track]);

  return {
    transfers,
    setTransfers,
    sendFile,
    retrySend,
    cancelSend,
    acceptFile,
    beginFrontendDrain,
    cancelFrontendDrain,
    flushTransferPersistence,
  };
}
