/**
 * Copy-job queue view — listen("browser-copy-event") + a browser_copy_jobs
 * re-sync on mount and on window focus (the useReceipts pattern). The Rust
 * side owns the authoritative queue (serial pump, survives webview
 * suspension); this hook never fabricates job state — events nudge it, and
 * every `done` re-syncs the full snapshot so a missed event self-heals.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import type { CopyEvent, CopyJobSnapshot, CopyRequest } from "../types/browser";
import * as api from "../lib/browser/api";
import { toBrowserError } from "../lib/browser/guards";
import { logger } from "../lib/logger";

const terminal = (job: CopyJobSnapshot) => job.state !== "queued" && job.state !== "running";

export function useBrowserTransfers() {
  const [jobs, setJobs] = useState<CopyJobSnapshot[]>([]);
  const [dismissed, setDismissed] = useState<ReadonlySet<number>>(new Set());
  const [pendingCancels, setPendingCancels] = useState<ReadonlySet<number>>(new Set());
  const [cancelErrors, setCancelErrors] = useState<Record<number, string>>({});
  const [liveError, setLiveError] = useState<string | null>(null);
  const cancelling = useRef(new Set<number>());
  const snapshotSeq = useRef(0);
  const appliedSeq = useRef(0);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const resync = useCallback(async () => {
    const seq = ++snapshotSeq.current;
    try {
      const snapshot = await api.browserCopyJobs();
      if (!mounted.current || seq < appliedSeq.current) return;
      appliedSeq.current = seq;
      setJobs((prev) => {
        const previous = new Map(prev.map((job) => [job.id, job]));
        return snapshot.map((job) => {
          const old = previous.get(job.id);
          // Terminal jobs cannot be revived by delayed snapshots or events.
          if (old && (terminal(old) && !terminal(job) || old.state === "running" && job.state === "queued")) return old;
          return job;
        });
      });
      const finished = new Set(snapshot.filter(terminal).map((job) => job.id));
      setPendingCancels((prev) => new Set([...prev].filter((id) => !finished.has(id))));
    } catch (e) {
      logger.debug("useBrowserTransfers", "resync failed:", e);
    }
  }, []);

  // Event application: progress updates in place; start/done trigger resync
  // (the registry is the source of truth — cheap and always consistent).
  const applyEvent = useCallback(
    (ev: CopyEvent) => {
      if (!mounted.current) return;
      if (ev.event === "progress") {
        setJobs((prev) =>
          prev.map((j) =>
            j.id === ev.jobId && !terminal(j)
              ? {
                  ...j,
                  state: "running" as const,
                  pct: ev.pct ?? j.pct,
                  rate: ev.rate ?? j.rate,
                  file: ev.file ?? j.file,
                }
              : j,
          ),
        );
      } else {
        void resync();
      }
    },
    [resync],
  );

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    let pollTimer: number | undefined;
    void api.listenCopy(applyEvent).then((fn) => {
      if (cancelled) fn();
      else {
        unlisten = fn;
        setLiveError(null);
      }
    }).catch((e) => {
      if (cancelled) return;
      setLiveError(`Live copy updates unavailable: ${toBrowserError(e).message}. Checking every 2 seconds.`);
      void resync();
      pollTimer = window.setInterval(() => void resync(), 2000);
    });
    return () => {
      cancelled = true;
      unlisten?.();
      if (pollTimer !== undefined) window.clearInterval(pollTimer);
    };
  }, [applyEvent, resync]);

  // Initial snapshot + re-sync on focus (webview suspension recovery).
  useEffect(() => {
    void resync();
    const onFocus = () => void resync();
    const onVisible = () => {
      if (document.visibilityState === "visible") void resync();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [resync]);

  /** Enqueue a copy. Returns the job id (throws the typed BrowserError). */
  const startCopy = useCallback(
    async (req: CopyRequest, onEnqueued?: (jobId: number) => void): Promise<number> => {
      try {
        const id = await api.browserCopy(req);
        // Register before a resync can publish an already-terminal job.
        onEnqueued?.(id);
        await resync();
        return id;
      } catch (e) {
        throw toBrowserError(e);
      }
    },
    [resync],
  );

  const cancel = useCallback(
    async (jobId: number) => {
      if (cancelling.current.has(jobId)) return;
      cancelling.current.add(jobId);
      setPendingCancels((prev) => new Set(prev).add(jobId));
      setCancelErrors((prev) => {
        const next = { ...prev };
        delete next[jobId];
        return next;
      });
      try {
        await api.browserCancelCopy(jobId);
        await resync();
      } catch (e) {
        logger.debug("useBrowserTransfers", "cancel failed:", e);
        if (mounted.current) {
          setPendingCancels((prev) => new Set([...prev].filter((id) => id !== jobId)));
          setCancelErrors((prev) => ({ ...prev, [jobId]: toBrowserError(e).message }));
        }
      } finally {
        cancelling.current.delete(jobId);
      }
    },
    [resync],
  );

  /**
   * Replace-on-exists: re-enqueue the SAME request with replace=true. Scope
   * revalidation (the source pane may have moved) happens in the dialog
   * layer before this is called (App.qml:371-383 port).
   */
  const replaceJob = useCallback(
    async (job: CopyJobSnapshot, onEnqueued?: (jobId: number) => void) => {
      const replaceNames = job.names === undefined ? job.request.replaceNames : [...new Set([
        ...(job.request.replaceNames ?? []),
        ...(job.names ?? []),
      ])];
      return startCopy({ ...job.request, replace: true, replaceNames }, onEnqueued);
    },
    [startCopy],
  );

  const dismiss = useCallback((jobId: number) => {
    setDismissed((prev) => {
      const next = new Set(prev);
      next.add(jobId);
      return next;
    });
  }, []);

  const visibleJobs = jobs.filter(
    (j) =>
      !dismissed.has(j.id) ||
      j.state === "running" ||
      j.state === "queued",
  );

  return { jobs: visibleJobs, startCopy, cancel, replaceJob, dismiss, resync, pendingCancels, cancelErrors, liveError };
}

export type BrowserTransfers = ReturnType<typeof useBrowserTransfers>;
