import { useCallback, useEffect, useRef, useState } from "react";
import { check as checkForUpdate, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { toErrorMsg } from "../lib/toErrorMsg";

export const CHECK_TIMEOUT_MS = 30_000;
export const DOWNLOAD_TIMEOUT_MS = 300_000;
export type UpdateStatus = "idle" | "checking" | "available" | "downloading" | "downloaded" | "draining" | "applying" | "ready" | "relaunching" | "error";
export type UpdateErrorStep = "check" | "download" | "apply" | "relaunch";
export interface UpdateCheckResult { status: UpdateStatus; error?: string }
export interface FrontendUpdateDrain {
  beginFrontendDrain: () => Promise<void>;
  cancelFrontendDrain: () => void;
  flushTransferPersistence: () => void;
}
export interface UseUpdaterApi {
  status: UpdateStatus;
  version?: string;
  date?: string;
  body?: string;
  progress?: number;
  activeCount?: number;
  error?: string;
  errorStep?: UpdateErrorStep;
  check: () => Promise<UpdateCheckResult>;
  download: () => Promise<void>;
  apply: () => Promise<void>;
  /** Relaunch an already applied update. */
  install: () => Promise<void>;
  cancelDrain: () => Promise<void>;
  dismiss: () => void;
}

export function useUpdater(frontend?: FrontendUpdateDrain): UseUpdaterApi {
  const [status, setStatus] = useState<UpdateStatus>("idle");
  const [version, setVersion] = useState<string>();
  const [date, setDate] = useState<string>();
  const [body, setBody] = useState<string>();
  const [progress, setProgress] = useState<number>();
  const [activeCount, setActiveCount] = useState<number>();
  const [error, setError] = useState<string>();
  const [errorStep, setErrorStep] = useState<UpdateErrorStep>();
  const frontendRef = useRef(frontend);
  frontendRef.current = frontend;
  const stateRef = useRef<{ status: UpdateStatus; error?: string; step?: UpdateErrorStep }>({ status: "idle" });
  const transition = useCallback((next: UpdateStatus, detail?: string, step?: UpdateErrorStep) => {
    stateRef.current = { status: next, error: detail, step };
    setStatus(next); setError(detail); setErrorStep(step);
  }, []);
  const mountedRef = useRef(true);
  const generationRef = useRef(0);
  const updateRef = useRef<Update | null>(null);
  const busyRef = useRef(false);
  const nativeBusyRef = useRef(new Set<Update>());
  const disposalRef = useRef(new Set<Update>());
  const closedRef = useRef(new WeakSet<Update>());
  const dispose = useCallback((update: Update | null) => {
    if (!update || closedRef.current.has(update)) return;
    if (nativeBusyRef.current.has(update)) { disposalRef.current.add(update); return; }
    closedRef.current.add(update);
    disposalRef.current.delete(update);
    void Promise.resolve().then(() => update.close()).catch(() => {});
  }, []);
  const replace = useCallback((update: Update | null) => {
    if (updateRef.current !== update) dispose(updateRef.current);
    updateRef.current = update;
  }, [dispose]);
  const releaseNative = useCallback((update: Update) => {
    nativeBusyRef.current.delete(update);
    if (disposalRef.current.has(update)) dispose(update);
  }, [dispose]);
  const drainEpochRef = useRef(0);
  const cancelWaitRef = useRef<(() => void) | null>(null);
  const reopeningRef = useRef<Promise<void> | null>(null);
  const reopen = useCallback(() => {
    // Cancellation and the operation's finally block share cleanup. Keep the
    // operation busy until this finishes so old cleanup cannot reopen a new drain.
    if (reopeningRef.current) return reopeningRef.current;
    const pending = Promise.resolve().then(async () => {
      await invoke("cancel_update_drain");
      // Reopen the backend before auto-accept can resume on the frontend.
      frontendRef.current?.cancelFrontendDrain();
    });
    reopeningRef.current = pending;
    void pending.finally(() => {
      if (reopeningRef.current === pending) reopeningRef.current = null;
    }).catch(() => {});
    return pending;
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      ++generationRef.current;
      ++drainEpochRef.current;
      cancelWaitRef.current?.();
      replace(null);
      if (stateRef.current.status === "draining") void reopen().catch(() => {});
    };
  }, [replace, reopen]);
  useEffect(() => {
    const subscription = listen<{ draining: boolean; activeCount: number }>("update-drain-status", ({ payload }) => {
      if (mountedRef.current && stateRef.current.status === "draining") setActiveCount(payload.activeCount);
    }).catch(() => () => {});
    return () => { void subscription.then((fn) => fn()).catch(() => {}); };
  }, []);

  const checkRef = useRef<() => Promise<UpdateCheckResult>>(async () => ({ status: "idle" }));
  const check = useCallback(async (): Promise<UpdateCheckResult> => {
    const current = stateRef.current;
    if (busyRef.current || current.status === "ready" || current.status === "downloaded" || current.step === "apply" || current.step === "relaunch") {
      return { status: current.status, error: current.error };
    }
    busyRef.current = true;
    const generation = generationRef.current;
    replace(null);
    transition("checking");
    try {
      const update = await checkForUpdate({ timeout: CHECK_TIMEOUT_MS });
      if (!mountedRef.current || generation !== generationRef.current) {
        dispose(update);
        return { status: "idle" };
      }
      replace(update);
      setVersion(update?.version); setDate(update?.date); setBody(update?.body);
      transition(update ? "available" : "idle");
      return { status: update ? "available" : "idle" };
    } catch (e) {
      const detail = toErrorMsg(e);
      if (mountedRef.current && generation === generationRef.current) transition("error", detail, "check");
      return { status: "error", error: detail };
    } finally {
      busyRef.current = false;
      // StrictMode may have remounted while the first native check settled.
      if (mountedRef.current && generation !== generationRef.current) void checkRef.current();
    }
  }, [dispose, replace, transition]);
  checkRef.current = check;

  const drain = useCallback(async (): Promise<boolean> => {
    const epoch = ++drainEpochRef.current;
    transition("draining");
    setActiveCount(undefined);
    const cancelled = new Promise<false>((resolve) => { cancelWaitRef.current = () => resolve(false); });
    try {
      const frontendDone = await Promise.race([
        (frontendRef.current?.beginFrontendDrain() ?? Promise.resolve()).then(() => true), cancelled,
      ]);
      if (!frontendDone || epoch !== drainEpochRef.current || !mountedRef.current) return false;
      const drained = await invoke<boolean>("begin_update_drain");
      // Let invoke continuations publish their final records before the flush.
      await Promise.resolve();
      return drained && mountedRef.current && epoch === drainEpochRef.current;
    } finally { cancelWaitRef.current = null; }
  }, [transition]);
  const apply = useCallback(async () => {
    if (busyRef.current || (stateRef.current.status !== "downloaded" && stateRef.current.step !== "apply")) return;
    const update = updateRef.current;
    if (!update) return;
    busyRef.current = true;
    try {
      if (!await drain()) { if (mountedRef.current) transition("downloaded"); return; }
      transition("applying");
      nativeBusyRef.current.add(update);
      frontendRef.current?.flushTransferPersistence();
      await update.install();
      if (mountedRef.current) transition("ready");
      replace(null);
    } catch (e) {
      if (mountedRef.current) transition("error", toErrorMsg(e), "apply");
    } finally {
      releaseNative(update);
      try { await reopen(); }
      catch (e) { if (mountedRef.current && stateRef.current.status !== "ready") transition("error", toErrorMsg(e), "apply"); }
      busyRef.current = false;
    }
  }, [drain, releaseNative, reopen, replace, transition]);

  const download = useCallback(async () => {
    if (busyRef.current) return;
    if (stateRef.current.step === "download") {
      // Failed verification or expired URLs require fresh metadata and ownership.
      const result = await check();
      if (result.status !== "available") return;
    }
    if (busyRef.current || stateRef.current.status !== "available") return;
    const update = updateRef.current;
    if (!update) return;
    busyRef.current = true;
    nativeBusyRef.current.add(update);
    transition("downloading");
    setProgress(undefined);
    let downloaded = false;
    try {
      let total = 0;
      let received = 0;
      await update.download((event) => {
        if (!mountedRef.current) return;
        if (event.event === "Started") {
          total = event.data.contentLength ?? 0;
          setProgress(total > 0 ? 0 : undefined);
        } else if (event.event === "Progress") {
          received += event.data.chunkLength;
          if (total > 0) setProgress(Math.min(100, Math.round(received / total * 100)));
        }
        // Finished precedes signature verification; only promise resolution is verified.
      }, { timeout: DOWNLOAD_TIMEOUT_MS });
      downloaded = true;
      if (mountedRef.current) { setProgress(100); transition("downloaded"); }
    } catch (e) {
      if (mountedRef.current) transition("error", toErrorMsg(e), "download");
    } finally {
      releaseNative(update);
      busyRef.current = false;
    }
    if (downloaded && mountedRef.current) await apply();
  }, [apply, check, releaseNative, transition]);

  const install = useCallback(async () => {
    if (busyRef.current || (stateRef.current.status !== "ready" && stateRef.current.step !== "relaunch")) return;
    busyRef.current = true;
    try {
      if (!await drain()) { if (mountedRef.current) transition("ready"); return; }
      transition("relaunching");
      frontendRef.current?.flushTransferPersistence();
      await relaunch();
    } catch (e) {
      if (mountedRef.current) transition("error", toErrorMsg(e), "relaunch");
    } finally {
      try { await reopen(); }
      catch (e) { if (mountedRef.current) transition("error", toErrorMsg(e), "relaunch"); }
      busyRef.current = false;
    }
  }, [drain, reopen, transition]);
  const cancelDrain = useCallback(async () => {
    if (stateRef.current.status !== "draining") return;
    ++drainEpochRef.current;
    cancelWaitRef.current?.();
    try { await reopen(); }
    catch (e) { if (mountedRef.current) transition("error", toErrorMsg(e), "apply"); }
  }, [reopen, transition]);
  const dismiss = useCallback(() => {
    if (busyRef.current) return;
    replace(null);
    setVersion(undefined); setDate(undefined); setBody(undefined); setProgress(undefined);
    transition("idle");
  }, [replace, transition]);
  useEffect(() => { void check(); }, [check]);
  return { status, version, date, body, progress, activeCount, error, errorStep, check, download, apply, install, cancelDrain, dismiss };
}
