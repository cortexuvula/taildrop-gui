/**
 * Copy-job queue view — listen("browser-copy-event") + a browser_copy_jobs
 * re-sync on mount and on window focus (the useReceipts pattern). The Rust
 * side owns the authoritative queue (serial pump, survives webview
 * suspension). Revisioned events patch known rows; snapshots reconcile the
 * full registry and retry independently of the live subscription.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import type { CopyEvent, CopyJobSnapshot, CopyRequest } from "../types/browser";
import * as api from "../lib/browser/api";
import { isActiveJobState, toBrowserError } from "../lib/browser/guards";
import { logger } from "../lib/logger";

const terminal = (job: CopyJobSnapshot) => !isActiveJobState(job.state);

function isUnsupportedCommandError(err: ReturnType<typeof toBrowserError>): boolean {
  return (
    err.kind === "unsupported" ||
    /unknown command|command .* not found|not found|not implemented|unhandled/i.test(err.message)
  );
}

/** Events and snapshots describe the same backend mutation/revision. */
function patchJob(job: CopyJobSnapshot, ev: CopyEvent): CopyJobSnapshot {
  if (job.rev !== undefined && ev.rev !== undefined && ev.rev < job.rev) return job;
  const newerRev = job.rev !== undefined && ev.rev !== undefined && ev.rev > job.rev;
  if (terminal(job) && ev.event !== "done" && !newerRev) return job;
  const progress = {
    pct: ev.pct ?? job.pct,
    rate: ev.rate ?? job.rate,
    file: ev.file ?? job.file,
  };
  const meta: Partial<CopyJobSnapshot> = {};
  if (ev.attempt !== undefined) meta.attempt = ev.attempt;
  if (ev.maxAttempts !== undefined) meta.maxAttempts = ev.maxAttempts;
  if (ev.nextRetryAtMs !== undefined) meta.nextRetryAtMs = ev.nextRetryAtMs;
  if (ev.resumedBytes !== undefined) meta.resumedBytes = ev.resumedBytes;
  if (ev.bytesTransferred !== undefined) meta.bytesTransferred = ev.bytesTransferred;
  if (ev.totalBytes !== undefined) meta.totalBytes = ev.totalBytes;
  if (ev.verified !== undefined) meta.verified = ev.verified;
  if (ev.failedItems !== undefined) meta.failedItems = ev.failedItems;

  if (ev.event === "done") {
    return {
      ...job,
      ...progress,
      ...meta,
      nextRetryAtMs: null,
      rev: ev.rev ?? job.rev,
      state: ev.state ?? (ev.cancelled ? "cancelled" : ev.ok ? "done" : "failed"),
      pct: ev.ok ? 100 : progress.pct,
      skipped: ev.skipped ?? job.skipped,
      error: ev.error,
      kind: ev.kind,
      names: ev.names,
      destinationChanged: ev.destinationChanged ?? job.destinationChanged,
    };
  }
  if (ev.event === "retrying") {
    return {
      ...job,
      ...progress,
      ...meta,
      state: "retrying",
      error: ev.error ?? job.error,
      kind: ev.kind ?? job.kind,
      rev: ev.rev ?? job.rev,
    };
  }
  if (ev.event === "paused") {
    return {
      ...job,
      ...progress,
      ...meta,
      state: "paused",
      rev: ev.rev ?? job.rev,
    };
  }
  if (ev.event === "resumed") {
    return {
      ...job,
      ...progress,
      ...meta,
      nextRetryAtMs: null,
      state: ev.state ?? "running",
      rev: ev.rev ?? job.rev,
    };
  }
  return {
    ...job,
    ...progress,
    ...meta,
    state: ev.state ?? "running",
    rev: ev.rev ?? job.rev,
  };
}

export function useBrowserTransfers() {
  const [jobs, setJobs] = useState<CopyJobSnapshot[]>([]);
  const [dismissed, setDismissed] = useState<ReadonlySet<number>>(new Set());
  const [pendingCancels, setPendingCancels] = useState<ReadonlySet<number>>(new Set());
  const [cancelErrors, setCancelErrors] = useState<Record<number, string>>({});
  const [pendingActions, setPendingActions] = useState<ReadonlySet<number>>(new Set());
  const [actionErrors, setActionErrors] = useState<Record<number, string>>({});
  const [liveError, setLiveError] = useState<string | null>(null);
  const [snapshotError, setSnapshotError] = useState<string | null>(null);
  const [retryAttempt, setRetryAttempt] = useState(0);
  const jobsRef = useRef<CopyJobSnapshot[]>([]);
  const eventClock = useRef(0);
  const eventPatches = useRef(new Map<number, { clock: number; event: CopyEvent }>());
  const cancelling = useRef(new Set<number>());
  const acting = useRef(new Set<number>());
  const snapshotSeq = useRef(0);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      ++snapshotSeq.current;
    };
  }, []);

  const publishJobs = useCallback((next: CopyJobSnapshot[]) => {
    jobsRef.current = next;
    setJobs(next);
    const finished = new Set(next.filter(terminal).map((job) => job.id));
    setPendingCancels((prev) => new Set([...prev].filter((id) => !finished.has(id))));
  }, []);

  const resync = useCallback(async () => {
    const seq = ++snapshotSeq.current;
    const started = eventClock.current;
    try {
      const snapshot = await api.browserCopyJobs();
      if (!mounted.current || seq !== snapshotSeq.current) return;
      const previous = new Map(jobsRef.current.map((job) => [job.id, job]));
      const next = snapshot.map((snapshotJob) => {
        const old = previous.get(snapshotJob.id);
        const patch = eventPatches.current.get(snapshotJob.id);
        let job = snapshotJob;
        if (patch) {
          const newer = job.rev !== undefined && patch.event.rev !== undefined
            ? patch.event.rev > job.rev : patch.clock > started;
          if (newer) job = patchJob(job, patch.event);
        }
        const snapshotNewerRev = old?.rev !== undefined && job.rev !== undefined && job.rev > old.rev;
        if (old && (
          old.rev !== undefined && job.rev !== undefined && old.rev > job.rev ||
          !snapshotNewerRev && (
            terminal(old) && !terminal(job) || old.state === "running" && job.state === "queued"
          )
        )) return old;
        return job;
      });
      // A snapshot requested before a newly observed job must not remove it.
      const ids = new Set(next.map((job) => job.id));
      for (const old of previous.values()) {
        if (!ids.has(old.id) && (eventPatches.current.get(old.id)?.clock ?? 0) > started) next.push(old);
      }
      publishJobs(next);
      setSnapshotError(null);
      setRetryAttempt(0);
      const present = new Set(next.filter((job) => !terminal(job)).map((job) => job.id));
      setPendingCancels((prev) => new Set([...prev].filter((id) => present.has(id))));
      for (const [id, patch] of eventPatches.current) {
        const job = snapshot.find((entry) => entry.id === id);
        if ((job?.rev !== undefined && patch.event.rev !== undefined && job.rev >= patch.event.rev) ||
            !ids.has(id) && patch.clock <= started) eventPatches.current.delete(id);
      }
    } catch (e) {
      if (!mounted.current || seq !== snapshotSeq.current) return;
      logger.debug("useBrowserTransfers", "resync failed:", e);
      setSnapshotError(`Couldn't refresh copy queue: ${toBrowserError(e).message}`);
      setRetryAttempt((attempt) => attempt + 1);
    }
  }, [publishJobs]);

  const applyEvent = useCallback((ev: CopyEvent) => {
    if (!mounted.current) return;
    const old = jobsRef.current.find((job) => job.id === ev.jobId);
    const previousPatch = eventPatches.current.get(ev.jobId);
    const revision = old?.rev ?? previousPatch?.event.rev;
    if (revision !== undefined && ev.rev !== undefined && ev.rev < revision) return;
    const newerRev = revision !== undefined && ev.rev !== undefined && ev.rev > revision;
    if ((old && terminal(old) || previousPatch?.event.event === "done") && ev.event !== "done" && !newerRev) return;
    const updated = old ? patchJob(old, ev) : undefined;
    const patch: CopyEvent = {
      ...previousPatch?.event, ...ev, rev: ev.rev,
      ...(updated ? { pct: updated.pct, rate: updated.rate, file: updated.file } : {}),
    };
    eventPatches.current.set(ev.jobId, { clock: ++eventClock.current, event: patch });
    if (updated) publishJobs(jobsRef.current.map((job) => job.id === ev.jobId ? updated : job));
    if (ev.event !== "progress") void resync();
  }, [publishJobs, resync]);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void api.listenCopy(applyEvent).then((fn) => {
      if (cancelled) fn();
      else {
        unlisten = fn;
        setLiveError(null);
        void resync();
      }
    }).catch((e) => {
      if (cancelled) return;
      setLiveError(`Live copy updates unavailable: ${toBrowserError(e).message}. Checking every 2 seconds.`);
      void resync();
    });
    return () => {
      cancelled = true;
      unlisten?.();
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

  // Retry snapshot failures with exponential backoff, independent of `jobs`
  // so 4 Hz progress events never starve the retry timer.
  useEffect(() => {
    if (!snapshotError) return;
    const delay = Math.min(500 * 2 ** Math.max(0, retryAttempt - 1), 10000);
    const timer = window.setTimeout(() => void resync(), delay);
    return () => window.clearTimeout(timer);
  }, [snapshotError, retryAttempt, resync]);

  // Active/cancelling rows or live-channel fallback reconcile on a stable 2 s
  // interval without resetting on each progress tick.
  const hasActiveJobs = jobs.some((job) => !terminal(job)) || pendingCancels.size > 0;
  const shouldReconcile = !snapshotError && (Boolean(liveError) || hasActiveJobs);
  useEffect(() => {
    if (!shouldReconcile) return;
    const timer = window.setInterval(() => void resync(), 2000);
    return () => window.clearInterval(timer);
  }, [shouldReconcile, resync]);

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

  const runJobAction = useCallback(
    async <T,>(jobId: number, work: () => Promise<T>): Promise<T | undefined> => {
      if (acting.current.has(jobId)) return undefined;
      acting.current.add(jobId);
      setPendingActions((prev) => new Set(prev).add(jobId));
      setActionErrors((prev) => {
        if (!(jobId in prev)) return prev;
        const next = { ...prev };
        delete next[jobId];
        return next;
      });
      try {
        return await work();
      } catch (e) {
        logger.debug("useBrowserTransfers", "job action failed:", e);
        if (mounted.current) {
          setActionErrors((prev) => ({ ...prev, [jobId]: toBrowserError(e).message }));
        }
        return undefined;
      } finally {
        acting.current.delete(jobId);
        if (mounted.current) {
          setPendingActions((prev) => new Set([...prev].filter((id) => id !== jobId)));
        }
      }
    },
    [],
  );

  /**
   * Retry a failed/cancelled job (or only its failed items when `onlyFailed`
   * is true). Falls back to re-submitting `job.request` via `startCopy` if
   * the backend/mock does not expose `browser_copy_retry` yet.
   */
  const retry = useCallback(
    async (jobId: number, onlyFailed = false): Promise<CopyJobSnapshot | number | undefined> =>
      runJobAction(jobId, async () => {
        const existing = jobsRef.current.find((job) => job.id === jobId);
        try {
          const retried = await api.browserCopyRetry(jobId, onlyFailed);
          if (mounted.current) {
            setDismissed((prev) => {
              if (!prev.has(retried.id) && !prev.has(jobId)) return prev;
              const next = new Set(prev);
              next.delete(retried.id);
              next.delete(jobId);
              return next;
            });
          }
          await resync();
          return retried;
        } catch (e) {
          const err = toBrowserError(e);
          if (isUnsupportedCommandError(err) && existing?.request) {
            const failedNames =
              onlyFailed && existing.failedItems && existing.failedItems.length > 0
                ? existing.failedItems.map((item) => item.name).filter((name) => name.length > 0)
                : undefined;
            const fallbackReq: CopyRequest = {
              ...existing.request,
              names: failedNames && failedNames.length > 0 ? failedNames : existing.request.names,
            };
            return await startCopy(fallbackReq);
          }
          throw err;
        }
      }),
    [resync, runJobAction, startCopy],
  );

  /** Pause an active or queued copy job. */
  const pause = useCallback(
    async (jobId: number): Promise<void> => {
      await runJobAction(jobId, async () => {
        await api.browserCopyPause(jobId);
        await resync();
      });
    },
    [resync, runJobAction],
  );

  /** Resume a paused copy job. */
  const resume = useCallback(
    async (jobId: number): Promise<void> => {
      await runJobAction(jobId, async () => {
        await api.browserCopyResume(jobId);
        await resync();
      });
    },
    [resync, runJobAction],
  );

  const dismiss = useCallback((jobId: number) => {
    const current = jobsRef.current.find((job) => job.id === jobId);
    if (current && !terminal(current)) return;
    setDismissed((prev) => {
      const next = new Set(prev);
      next.add(jobId);
      return next;
    });
  }, []);

  const visibleJobs = jobs.filter((j) => !dismissed.has(j.id) || !terminal(j));

  return {
    jobs: visibleJobs,
    startCopy,
    cancel,
    retry,
    pause,
    resume,
    replaceJob,
    dismiss,
    resync,
    pendingCancels,
    cancelErrors,
    pendingActions,
    actionErrors,
    liveError,
    snapshotError,
  };
}

export type BrowserTransfers = ReturnType<typeof useBrowserTransfers>;
