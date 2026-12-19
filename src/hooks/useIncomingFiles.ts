import { useState, useEffect, useCallback, useRef, type RefObject } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  isPermissionGranted,
  requestPermission,
  sendNotification,
} from "@tauri-apps/plugin-notification";
import type { IncomingFile, TransferRecord, AppSettings } from "../types";
import { toErrorMsg } from "../lib/toErrorMsg";
import { logger } from "../lib/logger";
import { sanitizeIncomingFiles } from "../lib/guards";
import { newId } from "../lib/id";

const MAX_TRANSFER_HISTORY = 200;
const ACCEPT_SUPPRESSION_MS = 30000;
/** Bounded exponential backoff for transient auto-accept failures (3 retries: 5s -> 15s -> 45s). */
export const AUTO_ACCEPT_RETRY_DELAYS_MS = [5_000, 15_000, 45_000] as const;

const PERMANENT_AUTO_ACCEPT_ERROR_RE =
  /disk full|no space left|insufficient disk space|enospc|permission denied|access denied|eacces|eperm|read-only|does not exist|enoent|not a directory|invalid path|save directory|cancelled|canceled|update is waiting/i;

const TRANSIENT_AUTO_ACCEPT_ERROR_RE =
  /timeout|timed out|etimedout|connection|econnreset|econnrefused|broken pipe|epipe|socket|unreachable|network|temporarily|busy|locked|sharing violation|in use|\beof\b|daemon|\b502\b|\b503\b|\b504\b|\b429\b|eagain|interrupted|eintr|try again/i;

/** True when an auto-accept failure looks transient and warrants bounded automatic retry. */
export function isTransientAutoAcceptError(errorMsg: string): boolean {
  if (!errorMsg || PERMANENT_AUTO_ACCEPT_ERROR_RE.test(errorMsg)) return false;
  return TRANSIENT_AUTO_ACCEPT_ERROR_RE.test(errorMsg);
}

interface AutoAcceptBackoffEntry {
  identity: string | undefined;
  /** Number of consecutive auto-accept failures recorded for this arrival. */
  failures: number;
  /** Epoch ms when the next automatic retry is permitted, or Infinity if permanently stopped. */
  nextRetryAt: number;
}

const incomingIdentity = (file: IncomingFile) =>
  JSON.stringify([file.name, file.size, file.peerName ?? null, file.landingId ?? null]);

export interface UseIncomingFilesOptions {
  settings: AppSettings;
  settingsRef: RefObject<AppSettings>;
  /**
   * TD-03: false until `useSettings` has applied persisted settings. While
   * false, this hook neither pushes receive settings to the backend nor
   * fires the destructive `get_incoming_files` catch-up: `settings` may
   * still hold DEFAULT_SETTINGS, and on CLI-fallback platforms that call
   * IS the download — draining pending inbox files into the default
   * Downloads dir instead of the user's persisted custom destination.
   */
  hydrated: boolean;
  /**
   * Append received transfer records (used by the auto-accept path). The
   * caller passes a state setter wrapper so this hook needn't own transfers.
   */
  appendTransfers: (records: TransferRecord[]) => void;
}

export interface IncomingBridge {
  peerNameFor: (name: string) => string | undefined;
  landingIdFor?: (name: string) => string | undefined;
  incomingFor?: (name: string) => IncomingFile | undefined;
  removeIncoming: (name: string) => void;
  markRecentlyAccepted: (name: string) => void;
  refreshIncoming: () => void | Promise<void>;
  /** Claim synchronously; racing manual, automatic and retry callers join. */
  runAccept: (name: string, run: () => Promise<string>) => Promise<string>;
}

export interface UseIncomingFilesResult {
  incomingFiles: IncomingFile[];
  beginFrontendDrain: () => Promise<void>;
  cancelFrontendDrain: () => void;
  /** Incoming-state operations exposed for useTransfers via the facade bridge. */
  bridgeRef: RefObject<IncomingBridge>;
  /**
   * Set when the backend receive loop has failed repeatedly (daemon
   * unreachable, unusable save dir, …). Rendered as a persistent banner so
   * silent "no files" states are impossible.
   */
  pollError: string | null;
}

/**
 * Tracks Tailscale incoming files from the backend's background receive
 * loop: `incoming-files-changed` is the single source of truth for the list
 * and `incoming-files-error` for persistent failures. The timed polling
 * lives in Rust now — WKWebView suspends DOM timers in a minimized window,
 * which used to stop the download on socket-less macOS/Windows until
 * refocus. This hook keeps the backend's receive settings in sync, emits
 * desktop notifications for new files, auto-accepts when enabled, and does a
 * one-shot catch-up fetch on mount/refocus for an instant list.
 */
export function useIncomingFiles(options: UseIncomingFilesOptions): UseIncomingFilesResult {
  const { settings, settingsRef, hydrated, appendTransfers } = options;

  const [incomingFiles, setIncomingFiles] = useState<IncomingFile[]>([]);
  const [pollError, setPollError] = useState<string | null>(null);

  const drainingRef = useRef(false);
  const autoPromiseRef = useRef<Promise<void> | null>(null);
  const autoAcceptingRef = useRef(false);
  const autoQueueRef = useRef<IncomingFile[]>([]);
  const batchFilesRef = useRef(new Set<string>());
  const seenIncomingRef = useRef(new Set<string>());
  const recentlyAcceptedRef = useRef(new Map<string, { identity: string | undefined; expires: number }>());
  // Smart bounded backoff for failed auto-accepts: checked ONLY by autoAcceptFiles
  // so failed items stay immediately visible in Incoming Files (and manually
  // retryable at any time). Transient errors back off 5s -> 15s -> 45s (max 3
  // automatic retries); permanent errors stop immediately. Cleared when
  // saveDirectory or autoAccept changes, or when the arrival disappears.
  const autoAcceptFailedRef = useRef(new Map<string, AutoAcceptBackoffEntry>());
  const claimsRef = useRef(new Map<string, { promise: Promise<string>; identity: string | undefined; disappeared: boolean }>());
  const incomingFilesRef = useRef<IncomingFile[]>([]);
  const authoritativeFilesRef = useRef<IncomingFile[]>([]);
  const incomingVersionRef = useRef(0);
  const settingsSyncSeqRef = useRef(0);
  const prevSettingsRef = useRef<{ saveDirectory: string; autoAccept: boolean } | null>(null);
  const expiryTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const autoRetryTimerRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const refreshRef = useRef<() => void | Promise<void>>(() => {});
  const reconcileRef = useRef<() => void>(() => {});
  const appendTransfersRef = useRef(appendTransfers);
  const mountedRef = useRef(true);

  useEffect(() => {
    appendTransfersRef.current = appendTransfers;
  }, [appendTransfers]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      ++incomingVersionRef.current;
      clearTimeout(expiryTimerRef.current);
      clearTimeout(autoRetryTimerRef.current);
    };
  }, []);

  const showIncoming = useCallback((files: IncomingFile[]) => {
    incomingFilesRef.current = files;
    setIncomingFiles(files);
  }, []);

  const scheduleExpiry = useCallback(function schedule() {
    clearTimeout(expiryTimerRef.current);
    const expiries = [...recentlyAcceptedRef.current.values()].map((entry) => entry.expires);
    if (expiries.length === 0 || !mountedRef.current) return;
    expiryTimerRef.current = setTimeout(() => {
      for (const [name, entry] of recentlyAcceptedRef.current) {
        if (entry.expires <= Date.now()) recentlyAcceptedRef.current.delete(name);
      }
      schedule();
      // A changed-list-only backend need not emit again after suppression.
      void refreshRef.current();
    }, Math.max(0, Math.min(...expiries) - Date.now()));
  }, []);

  const suppressed = useCallback((file: IncomingFile) => {
    const entry = recentlyAcceptedRef.current.get(file.name);
    return entry !== undefined && entry.expires > Date.now() &&
      (entry.identity === undefined || entry.identity === incomingIdentity(file));
  }, []);

  const scheduleAutoRetry = useCallback(function scheduleRetry() {
    clearTimeout(autoRetryTimerRef.current);
    if (!mountedRef.current) return;
    const now = Date.now();
    const upcoming = [...autoAcceptFailedRef.current.values()]
      .map((entry) => entry.nextRetryAt)
      .filter((t) => Number.isFinite(t) && t > now);
    if (upcoming.length === 0) return;
    const nextAt = Math.min(...upcoming);
    autoRetryTimerRef.current = setTimeout(() => {
      if (!mountedRef.current) return;
      if (settingsRef.current.autoAccept && !drainingRef.current) {
        reconcileRef.current();
      }
      scheduleRetry();
    }, Math.max(0, nextAt - now));
  }, [settingsRef]);

  const isAutoAcceptFailed = useCallback((file: IncomingFile) => {
    const entry = autoAcceptFailedRef.current.get(file.name);
    if (!entry) return false;
    if (entry.identity !== undefined && entry.identity !== incomingIdentity(file)) {
      return false;
    }
    return Date.now() < entry.nextRetryAt;
  }, []);

  const runAccept = useCallback((name: string, run: () => Promise<string>) => {
    const active = claimsRef.current.get(name);
    if (active) return active.promise;
    if (drainingRef.current) return Promise.reject(new Error("Update is waiting for transfers"));
    const file = authoritativeFilesRef.current.find((entry) => entry.name === name);
    const identity = file ? incomingIdentity(file) : undefined;
    // Claim before any callback/IPC runs and remove retained automatic work.
    ++incomingVersionRef.current;
    autoQueueRef.current = autoQueueRef.current.filter((entry) => entry.name !== name);
    showIncoming(incomingFilesRef.current.filter((entry) => entry.name !== name));
    const claim = { identity, disappeared: false, promise: undefined as unknown as Promise<string> };
    let succeeded = false;
    let failError: unknown;
    claim.promise = Promise.resolve().then(run).then((res) => {
      succeeded = true;
      return res;
    }).catch((err) => {
      failError = err;
      throw err;
    }).finally(() => {
      claimsRef.current.delete(name);
      if (succeeded) {
        autoAcceptFailedRef.current.delete(name);
        if (!claim.disappeared) {
          recentlyAcceptedRef.current.set(name, { identity, expires: Date.now() + ACCEPT_SUPPRESSION_MS });
        }
      } else if (settingsRef.current.autoAccept && !claim.disappeared) {
        const errMsg = toErrorMsg(failError);
        const prev = autoAcceptFailedRef.current.get(name);
        if (isTransientAutoAcceptError(errMsg)) {
          const prevFailures =
            prev && (prev.identity === undefined || prev.identity === identity)
              ? prev.failures
              : 0;
          const nextFailures = prevFailures + 1;
          const delay = AUTO_ACCEPT_RETRY_DELAYS_MS[nextFailures - 1];
          const nextRetryAt = delay !== undefined ? Date.now() + delay : Infinity;
          autoAcceptFailedRef.current.set(name, {
            identity,
            failures: nextFailures,
            nextRetryAt,
          });
        } else {
          autoAcceptFailedRef.current.set(name, {
            identity,
            failures: AUTO_ACCEPT_RETRY_DELAYS_MS.length + 1,
            nextRetryAt: Infinity,
          });
        }
      }
      scheduleExpiry();
      scheduleAutoRetry();
      if (!mountedRef.current) return;
      // A distinct arrival may have been hidden behind the filename claim,
      // or a failed accept should restore the file immediately for manual retry.
      if (claim.disappeared && authoritativeFilesRef.current.some((entry) => entry.name === name)) {
        reconcileRef.current();
      } else if (!succeeded) {
        showIncoming(
          authoritativeFilesRef.current.filter(
            (entry) =>
              !claimsRef.current.has(entry.name) &&
              !suppressed(entry) &&
              !batchFilesRef.current.has(entry.name),
          ),
        );
      }
    });
    claimsRef.current.set(name, claim);
    return claim.promise;
  }, [scheduleAutoRetry, scheduleExpiry, settingsRef, showIncoming, suppressed]);

  const autoAcceptFiles = useCallback(async (files: IncomingFile[]) => {
    autoQueueRef.current = files;
    if (autoAcceptingRef.current) return;
    autoAcceptingRef.current = true;
    batchFilesRef.current = new Set(files.map((file) => file.name));
    try {
      while (mountedRef.current && !drainingRef.current && settingsRef.current.autoAccept && autoQueueRef.current.length > 0) {
        const file = autoQueueRef.current.shift()!;
        // Every dispatch revalidates the latest snapshot and shared ownership.
        if (claimsRef.current.has(file.name) || suppressed(file) || isAutoAcceptFailed(file) ||
            !authoritativeFilesRef.current.some((entry) => incomingIdentity(entry) === incomingIdentity(file))) continue;
        const receiveId = newId();
        const record: TransferRecord = {
          id: receiveId, receiveId, filename: file.name, peerName: file.peerName ?? "incoming",
          direction: "received", timestamp: Date.now(), status: "receiving",
        };
        try {
          const savedPath = await runAccept(file.name, () => invoke<string>("accept_file", {
            name: file.name,
            saveDir: settingsRef.current.saveDirectory,
            receiveId,
            ...(file.landingId ? { landingId: file.landingId } : {}),
          }));
          if (mountedRef.current) appendTransfersRef.current([{ ...record, status: "success", savedPath }]);
        } catch (e) {
          batchFilesRef.current.delete(file.name);
          if (mountedRef.current) {
            appendTransfersRef.current([{ ...record, status: "error", error: `Auto-accept failed: ${toErrorMsg(e)}` }]);
            showIncoming(
              authoritativeFilesRef.current.filter(
                (entry) =>
                  !claimsRef.current.has(entry.name) &&
                  !suppressed(entry) &&
                  !batchFilesRef.current.has(entry.name),
              ),
            );
          }
        }
      }
    } finally {
      autoAcceptingRef.current = false;
      batchFilesRef.current.clear();
      if (mountedRef.current) {
        showIncoming(authoritativeFilesRef.current.filter((file) => !claimsRef.current.has(file.name) && !suppressed(file)));
      }
    }
  }, [isAutoAcceptFailed, runAccept, settingsRef, showIncoming, suppressed]);

  // Send desktop notification for new incoming files.
  const notifyIncoming = useCallback(async (files: IncomingFile[]) => {
    // A6: reconcile seen keys against EVERY snapshot, including EMPTY ones —
    // a file that disappeared must re-arm its notification key, so a later
    // DISTINCT transfer with the same name/size notifies again. An unchanged
    // snapshot keeps its keys (duplicate suppression preserved).
    const fileKey = incomingIdentity;
    const currentKeys = new Set(files.map(fileKey));
    for (const key of seenIncomingRef.current) {
      if (!currentKeys.has(key)) seenIncomingRef.current.delete(key);
    }
    if (!settingsRef.current.notifications) return;
    const newFiles = files.filter((f) => !seenIncomingRef.current.has(fileKey(f)));
    if (newFiles.length === 0) return;

    for (const f of newFiles) {
      seenIncomingRef.current.add(fileKey(f));
    }

    try {
      let granted = await isPermissionGranted();
      if (!granted) {
        const perm = await requestPermission();
        granted = perm === "granted";
      }
      if (!granted) return;

      if (newFiles.length === 1) {
        sendNotification({
          title: "TailDrop — Incoming File",
          body: newFiles[0].name,
        });
      } else {
        sendNotification({
          title: "TailDrop — Incoming Files",
          body: `${newFiles.length} files waiting to be accepted`,
        });
      }
    } catch {
      // notifications not supported or permission denied
    }
  }, [settingsRef]);

  // Apply a fresh incoming-files list — from a backend
  // `incoming-files-changed` event or a one-shot catch-up fetch. Sanitizes
  // the boundary, drops recently-accepted names (poll race prevention), then
  // notifies / auto-accepts / updates state.
  const applyIncoming = useCallback(
    (rawList: unknown) => {
      if (!mountedRef.current) return;
      // Sanitize the boundary: malformed entries are dropped, and a
      // non-array payload becomes an empty list rather than a crash.
      const files = sanitizeIncomingFiles(rawList);
      setPollError(null);

      authoritativeFilesRef.current = files;
      // Authoritative disappearance immediately rearms a name, including
      // disappearance observed while its accept is still in flight.
      for (const [name, claim] of claimsRef.current) {
        if (!files.some((file) => file.name === name &&
            (claim.identity === undefined || incomingIdentity(file) === claim.identity))) claim.disappeared = true;
      }
      for (const [name, entry] of recentlyAcceptedRef.current) {
        if (entry.expires <= Date.now() || !files.some((file) => file.name === name &&
            (entry.identity === undefined || incomingIdentity(file) === entry.identity))) recentlyAcceptedRef.current.delete(name);
      }
      for (const [name, failed] of autoAcceptFailedRef.current) {
        if (!files.some((file) => file.name === name &&
            (failed.identity === undefined || incomingIdentity(file) === failed.identity))) {
          autoAcceptFailedRef.current.delete(name);
        }
      }
      scheduleExpiry();
      scheduleAutoRetry();
      const filtered = files.filter((file) => !claimsRef.current.has(file.name) && !suppressed(file));
      const autoEligible = filtered.filter((file) => !isAutoAcceptFailed(file));
      // Only notify for non-auto-accept mode — when auto-accept is on,
      // files are handled silently and a desktop notification would be
      // noisy for something the user doesn't need to act on. Called for
      // EVERY snapshot (A6) so empty snapshots re-arm notification keys.
      if (!settingsRef.current.autoAccept) {
        void notifyIncoming(filtered);
      }
      if (autoAcceptingRef.current) {
        autoQueueRef.current = autoEligible;
        showIncoming(filtered.filter((file) => !batchFilesRef.current.has(file.name)));
      } else if (!drainingRef.current && settingsRef.current.autoAccept && autoEligible.length > 0) {
        const autoNames = new Set(autoEligible.map((file) => file.name));
        showIncoming(filtered.filter((file) => !autoNames.has(file.name)));
        autoPromiseRef.current = autoAcceptFiles(autoEligible);
      } else {
        showIncoming(filtered);
      }
    },
    [autoAcceptFiles, isAutoAcceptFailed, notifyIncoming, scheduleAutoRetry, scheduleExpiry, settingsRef, showIncoming, suppressed],
  );

  useEffect(() => {
    reconcileRef.current = () => applyIncoming(authoritativeFilesRef.current);
  }, [applyIncoming]);

  // The backend receive loop is the single source of truth for the incoming
  // list and for persistent receive failures (emitted after repeated
  // failures, mirroring the old 3-strike poll threshold).
  useEffect(() => {
    const unlistenChanged = listen<unknown>("incoming-files-changed", (event) => {
      ++incomingVersionRef.current;
      applyIncoming(event.payload);
    });
    const unlistenError = listen<string>("incoming-files-error", (event) => {
      if (!mountedRef.current) return;
      setPollError(
        typeof event.payload === "string" ? event.payload : toErrorMsg(event.payload),
      );
    });
    return () => {
      // Swallow rejections from a failed listen() or a throwing unlisten fn.
      unlistenChanged.then((fn) => fn()).catch(() => {});
      unlistenError.then((fn) => fn()).catch(() => {});
    };
  }, [applyIncoming]);

  // Keep the backend's shared receive settings in sync — its loop uses these
  // for every poll, including the ones that happen while this webview is
  // suspended in a minimized window.
  //
  // TD-03: gated on `hydrated` — the FIRST push must carry the persisted
  // save directory, not DEFAULT_SETTINGS, or the backend loop could start
  // draining into the default Downloads dir before hydration lands.
  useEffect(() => {
    if (!hydrated) return;
    const prev = prevSettingsRef.current;
    const settingsChanged =
      prev !== null &&
      (prev.saveDirectory !== settings.saveDirectory || prev.autoAccept !== settings.autoAccept);
    const autoAcceptTurnedOn = settings.autoAccept && (!prev || !prev.autoAccept);
    prevSettingsRef.current = {
      saveDirectory: settings.saveDirectory,
      autoAccept: settings.autoAccept,
    };
    if (settingsChanged) {
      autoAcceptFailedRef.current.clear();
      clearTimeout(autoRetryTimerRef.current);
    }
    ++incomingVersionRef.current;
    const syncSeq = ++settingsSyncSeqRef.current;
    invoke("set_receive_settings", {
      saveDir: settings.saveDirectory,
      autoAccept: settings.autoAccept,
    }).then(
      () => {
        if (!mountedRef.current || syncSeq !== settingsSyncSeqRef.current) return;
        // Clear any stale pollError immediately (e.g. invalid saveDirectory fixed
        // within the backend's 8s idle sleep) and reconcile pending files.
        void refreshRef.current();
      },
      (e) => {
        logger.warn("useIncomingFiles", "set_receive_settings failed:", toErrorMsg(e));
      },
    );
    // TD-06 (reopen): when auto-accept turns on, files ALREADY sitting in the
    // pending list must be reconciled immediately. On list-only backends an
    // unchanged inbox produces no new `incoming-files-changed` event, so
    // without this the file waits for refocus/another trigger before being
    // accepted. Re-feed the current list through applyIncoming, which runs
    // the auto-accept path when the setting is enabled.
    if (autoAcceptTurnedOn && incomingFilesRef.current.length > 0) {
      applyIncoming(authoritativeFilesRef.current);
    }
  }, [hydrated, settings.saveDirectory, settings.autoAccept, applyIncoming]);

  // One-shot catch-up fetch: on mount and when the window regains
  // visibility/focus, ask the backend for the current list so the UI is
  // instant. This is NOT the periodic receive loop — that lives in Rust —
  // but it is the same list/download call, so files the backend already
  // received while minimized appear immediately on refocus.
  //
  // TD-03: `hydratedRef` gates the catch-up fetch — before settings hydration
  // the saveDir would be the default, and on CLI-fallback platforms this
  // call drains pending inbox files into it. A ref (not state) so the
  // callback identity stays stable and focus/visibility handlers read the
  // latest value without re-subscribing.
  const hydratedRef = useRef(false);

  const catchUpRef = useRef<Promise<void> | null>(null);
  const catchUpQueuedRef = useRef(false);
  const refreshIncoming = useCallback((): Promise<void> => {
    if (drainingRef.current || !hydratedRef.current || !mountedRef.current) return Promise.resolve();
    if (catchUpRef.current) {
      catchUpQueuedRef.current = true;
      return catchUpRef.current;
    }
    const request = Promise.resolve().then(async () => {
      do {
        if (drainingRef.current) return;
        catchUpQueuedRef.current = false;
        const version = incomingVersionRef.current;
        try {
          const result = await invoke<unknown>("get_incoming_files", {
            saveDir: settingsRef.current.saveDirectory,
          });
          if (!mountedRef.current) return;
          if (version === incomingVersionRef.current) applyIncoming(result);
          else catchUpQueuedRef.current = true;
        } catch (e) {
          logger.debug("useIncomingFiles", "catch-up fetch failed:", toErrorMsg(e));
        }
      } while (!drainingRef.current && catchUpQueuedRef.current && mountedRef.current && hydratedRef.current);
    }).finally(() => { catchUpRef.current = null; });
    catchUpRef.current = request;
    return request;
  }, [applyIncoming, settingsRef]);

  useEffect(() => { refreshRef.current = refreshIncoming; }, [refreshIncoming]);

  useEffect(() => {
    hydratedRef.current = hydrated;
    // Fire the deferred catch-up as soon as settings become authoritative.
    if (hydrated) void refreshIncoming();
  }, [hydrated, refreshIncoming]);

  // When the window regains visibility or focus, fire an immediate catch-up.
  // visibilitychange covers minimize/un-minimize, and the Tauri window focus
  // event covers occlusion (another window on top) — which
  // visibilitychange does NOT fire for (known Tauri bug #6864).
  useEffect(() => {
    let disposed = false;
    const handleVisible = () => {
      if (!document.hidden) void refreshIncoming();
    };
    document.addEventListener("visibilitychange", handleVisible);

    let unlistenFocus: (() => void) | undefined;
    getCurrentWindow()
      .onFocusChanged(({ payload: focused }: { payload: boolean }) => {
        if (focused && !disposed) void refreshIncoming();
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
  }, [refreshIncoming]);

  // Expose incoming-state operations via a ref so useTransfers' accept handler
  // can read/mutate incoming state without owning it. The facade hands this
  // ref to useTransfers. The methods are stable (they read from refs / use
  // state setters); refreshIncoming is rebound in an effect (not during
  // render) to stay StrictMode/concurrent-safe while keeping its closure fresh.
  const bridgeRef = useRef<IncomingBridge>({
    peerNameFor: (name: string) =>
      authoritativeFilesRef.current.find((f) => f.name === name)?.peerName ?? undefined,
    landingIdFor: (name: string) =>
      authoritativeFilesRef.current.find((f) => f.name === name)?.landingId,
    incomingFor: (name: string) =>
      authoritativeFilesRef.current.find((f) => f.name === name),
    removeIncoming: (name: string) => {
      autoQueueRef.current = autoQueueRef.current.filter((file) => file.name !== name);
      showIncoming(incomingFilesRef.current.filter((file) => file.name !== name));
    },
    markRecentlyAccepted: (name: string) => {
      const file = authoritativeFilesRef.current.find((entry) => entry.name === name);
      recentlyAcceptedRef.current.set(name, { identity: file ? incomingIdentity(file) : undefined, expires: Date.now() + ACCEPT_SUPPRESSION_MS });
      scheduleExpiry();
    },
    runAccept,
    refreshIncoming: () => {},
  });
  const refresh = refreshIncoming;
  useEffect(() => {
    bridgeRef.current.refreshIncoming = () => refresh();
    bridgeRef.current.runAccept = runAccept;
  }, [refresh, runAccept]);

  const beginFrontendDrain = useCallback(async () => {
    drainingRef.current = true;
    await Promise.allSettled([
      ...[...claimsRef.current.values()].map((claim) => claim.promise),
      autoPromiseRef.current, catchUpRef.current,
    ]);
  }, []);
  const cancelFrontendDrain = useCallback(() => {
    drainingRef.current = false;
    reconcileRef.current();
  }, []);
  return { incomingFiles, bridgeRef, pollError, beginFrontendDrain, cancelFrontendDrain };
}

export { MAX_TRANSFER_HISTORY };
