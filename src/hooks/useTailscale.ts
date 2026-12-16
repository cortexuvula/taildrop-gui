import { useCallback, useEffect, useRef, type RefObject } from "react";
import type { TransferRecord } from "../types";
import { browserSetFinishNotifications } from "../lib/browser/api";
import { useSettings } from "./useSettings";
import { usePeers } from "./usePeers";
import { useTransfers, pruneTransferHistory, type IncomingBridge, type SendErrorInfoLike } from "./useTransfers";
import { useIncomingFiles } from "./useIncomingFiles";

export { type SendErrorInfoLike } from "./useTransfers";

export interface UseTailscaleOptions {
  /** Invoked when a manual send or accept fails. Pure notification; the hook
   * still writes the red transfer-history row. The component layer wires this
   * to a toast. */
  onSendError?: (info: SendErrorInfoLike) => void;
}

/**
 * Thin facade over the four focused sub-hooks. The return shape matches the
 * properties the monolithic hook exposed so existing consumers (App.tsx) need
 * no changes.
 *
 * Wiring notes:
 * - `incomingBridgeRef` is created here and passed to useTransfers, then
 *   populated from useIncomingFiles' `bridgeRef`. This lets useTransfers'
 *   async accept handler read/mutate incoming state without owning it. The
 *   handlers only fire post-render, so the ref is always populated before use.
 * - `appendTransfers` lets useIncomingFiles push auto-accept outcomes into
 *   transfer history without owning that state.
 */
export function useTailscale(options?: UseTailscaleOptions) {
  const { settings, settingsRef, updateSettings, hydrated, saveDirError } = useSettings();
  const { peers, loading, error, visiblePeers } = usePeers(settings);

  // Keep the latest onSendError callback in a ref so the send/accept closures
  // don't need it in their dependency arrays. Updated in an effect (not
  // during render) to stay StrictMode/concurrent-safe.
  const onSendErrorRef: RefObject<((info: SendErrorInfoLike) => void) | undefined> =
    useRef(options?.onSendError);
  const onSendError = options?.onSendError;
  useEffect(() => {
    onSendErrorRef.current = onSendError;
  }, [onSendError]);

  // S-2 (owner decision): copy-finish notifications fire from the RUST pump
  // (they must survive a suspended webview), so the pump can't read the
  // webview-owned "Desktop notifications" toggle directly. This hook is the
  // settings owner: ONE effect mirrors the toggle into the browser config
  // after hydration (TD-03: never push pre-hydration defaults as truth) and
  // on every change. Best-effort — Rust's persisted default is OFF.
  useEffect(() => {
    if (!hydrated) return;
    browserSetFinishNotifications(settings.notifications).catch(() => {
      // Mirror failure is not actionable here; Rust keeps its last value
      // (default off), which is the safe direction.
    });
  }, [hydrated, settings.notifications]);

  // Bridge between useIncomingFiles (owner) and useTransfers (consumer).
  // Created here as a mutable ref, populated below once useIncomingFiles
  // returns its own bridge ref.
  const incomingBridgeRef = useRef<IncomingBridge | null>(null);

  const { transfers, setTransfers, sendFile, acceptFile, beginFrontendDrain: drainTransfers, cancelFrontendDrain: resumeTransfers, flushTransferPersistence } = useTransfers({
    settingsRef,
    onSendErrorRef,
    incomingBridgeRef,
  });

  const appendTransfers = useCallback(
    (records: TransferRecord[]) => {
      setTransfers((prev) => pruneTransferHistory([...records, ...prev]));
    },
    [],
  );

  const { incomingFiles, bridgeRef, pollError, beginFrontendDrain: drainIncoming, cancelFrontendDrain: resumeIncoming } = useIncomingFiles({
    settings,
    settingsRef,
    hydrated,
    appendTransfers,
  });
  // Wire the incoming bridge into the ref useTransfers reads. The methods are
  // stable across renders; refreshIncoming is rebound each render, so the
  // assignment happens in an effect rather than during render.
  const bridge = bridgeRef.current;
  useEffect(() => {
    incomingBridgeRef.current = bridge;
  }, [bridge]);

  const beginFrontendDrain = useCallback(async () => {
    await Promise.all([drainTransfers(), drainIncoming()]);
  }, [drainTransfers, drainIncoming]);
  const cancelFrontendDrain = useCallback(() => {
    resumeTransfers();
    resumeIncoming();
  }, [resumeTransfers, resumeIncoming]);
  return {
    beginFrontendDrain, cancelFrontendDrain, flushTransferPersistence,
    peers,
    visiblePeers,
    incomingFiles,
    transfers,
    settings,
    loading,
    error,
    sendFile,
    acceptFile,
    updateSettings,
    saveDirError,
    pollError,
    incomingBridgeRef,
  };
}
