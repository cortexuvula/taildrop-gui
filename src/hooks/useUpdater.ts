import { useCallback, useEffect, useRef, useState } from "react";
import { check as checkForUpdate, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import { toErrorMsg } from "../lib/toErrorMsg";

export type UpdateStatus =
  | "idle"
  | "checking"
  | "available"
  | "downloading"
  | "ready"
  | "error";

export type UpdateErrorStep = "check" | "download" | "install";

export interface UpdateCheckResult {
  status: UpdateStatus;
  error?: string;
}

export interface UseUpdaterApi {
  status: UpdateStatus;
  version?: string;
  date?: string;
  body?: string;
  progress?: number;
  error?: string;
  errorStep?: UpdateErrorStep;
  check: () => Promise<UpdateCheckResult>;
  download: () => Promise<void>;
  install: () => Promise<void>;
  dismiss: () => void;
}

export function useUpdater(): UseUpdaterApi {
  const [status, setStatus] = useState<UpdateStatus>("idle");
  const [version, setVersion] = useState<string | undefined>();
  const [date, setDate] = useState<string | undefined>();
  const [body, setBody] = useState<string | undefined>();
  const [progress, setProgress] = useState<number | undefined>();
  const [error, setError] = useState<string | undefined>();
  const [errorStep, setErrorStep] = useState<UpdateErrorStep | undefined>();
  const errorRef = useRef<string | undefined>(undefined);
  const errorStepRef = useRef<UpdateErrorStep | undefined>(undefined);
  const setFailure = useCallback((detail?: string, step?: UpdateErrorStep) => {
    errorRef.current = detail;
    errorStepRef.current = step;
    setError(detail);
    setErrorStep(step);
  }, []);

  // Update this mirror synchronously so stable callbacks see pending work
  // before React has committed the next render.
  const statusRef = useRef<UpdateStatus>(status);
  const setStatusTracked = useCallback((next: UpdateStatus) => {
    statusRef.current = next;
    setStatus(next);
  }, []);

  // Lifecycle guard for the async download/install path.
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Hold the resolved Update object so download() can act on it without a
  // re-check. Ref because it's not render-relevant state.
  const updateRef = useRef<Update | null>(null);
  // Guard against double-invocation (rapid button presses, StrictMode effects).
  const checkingRef = useRef(false);
  const downloadingRef = useRef(false);
  const installingRef = useRef(false);

  const check = useCallback(async (): Promise<UpdateCheckResult> => {
    // Never discard a downloaded bundle or replace an update being installed.
    if (checkingRef.current || downloadingRef.current || installingRef.current ||
        statusRef.current === "ready" || errorStepRef.current === "install") {
      return { status: statusRef.current, error: errorRef.current };
    }
    checkingRef.current = true;
    setStatusTracked("checking");
    setFailure();
    let result: UpdateCheckResult = { status: "idle" };
    try {
      const update = await checkForUpdate();
      if (update) {
        updateRef.current = update;
        setVersion(update.version);
        setDate(update.date);
        setBody(update.body);
        setStatusTracked("available");
        result = { status: "available" };
      } else {
        updateRef.current = null;
        setVersion(undefined);
        setDate(undefined);
        setBody(undefined);
        setStatusTracked("idle");
        result = { status: "idle" };
      }
    } catch (e) {
      updateRef.current = null;
      const detail = toErrorMsg(e);
      setFailure(detail, "check");
      setStatusTracked("error");
      result = { status: "error", error: detail };
    } finally {
      checkingRef.current = false;
    }
    return result;
  }, [setFailure, setStatusTracked]);

  const download = useCallback(async () => {
    if (checkingRef.current || downloadingRef.current || installingRef.current ||
        statusRef.current === "ready" || errorStepRef.current === "install") return;
    const update = updateRef.current;
    if (!update) return; // no-op unless an update is available
    downloadingRef.current = true;
    setStatusTracked("downloading");
    setProgress(0);
    setFailure();
    try {
      let total = 0;
      let downloaded = 0;
      await update.downloadAndInstall((event) => {
        if (!mountedRef.current) return;
        switch (event.event) {
          case "Started":
            total = event.data.contentLength ?? 0;
            break;
          case "Progress":
            downloaded += event.data.chunkLength ?? 0;
            if (total > 0) {
              setProgress(Math.min(100, Math.round((downloaded / total) * 100)));
            }
            break;
          case "Finished":
            setProgress(100);
            break;
        }
      });
      // downloadAndInstall has written the new bundle; await relaunch.
      if (mountedRef.current) setStatusTracked("ready");
    } catch (e) {
      if (mountedRef.current) {
        setFailure(toErrorMsg(e), "download");
        setStatusTracked("error");
      }
    } finally {
      downloadingRef.current = false;
    }
  }, [setFailure, setStatusTracked]);

  const install = useCallback(async () => {
    if (installingRef.current ||
        (statusRef.current !== "ready" && errorStepRef.current !== "install")) return;
    installingRef.current = true;
    setFailure();
    setStatusTracked("ready");
    try {
      await relaunch();
    } catch (e) {
      if (mountedRef.current) {
        setFailure(toErrorMsg(e), "install");
        setStatusTracked("error");
      }
    } finally {
      installingRef.current = false;
    }
  }, [setFailure, setStatusTracked]);

  const dismiss = useCallback(() => {
    if (checkingRef.current || downloadingRef.current || installingRef.current) return;
    setStatusTracked("idle");
    setVersion(undefined);
    setDate(undefined);
    setBody(undefined);
    setProgress(undefined);
    setFailure();
    updateRef.current = null;
  }, [setFailure, setStatusTracked]);

  // Auto-check on launch (once per mount). Failures are silent here — the
  // caller decides whether to surface them (auto-check: no; manual: yes).
  useEffect(() => {
    void check();
  }, [check]);

  return {
    status,
    version,
    date,
    body,
    progress,
    error,
    errorStep,
    check,
    download,
    install,
    dismiss,
  };
}
