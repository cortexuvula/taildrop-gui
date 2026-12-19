/**
 * Transfer queue rows — port of App.qml:666-798, extended for Phase 1 & 2
 * reliability UX: queued / running / retrying (live backoff + resume offset) /
 * paused / done (Verified & Resumed badges, partial Retry N failed) /
 * failed|error (Retry, Retry N failed, Replace on exists) / cancelled (Retry).
 *
 * All remote-supplied strings (labels, file names, errors) render as plain
 * text through React escaping — never dangerouslySetInnerHTML.
 */
import { useEffect, useState } from "react";
import type { CopyJobSnapshot } from "../../types/browser";
import { formatSize } from "../../lib/format";
import { isFailedJobState } from "../../lib/browser/guards";

export interface TransferQueueProps {
  jobs: CopyJobSnapshot[];
  /** Display name for a target ("local" → "This computer"). */
  nameFor: (target: string) => string;
  onCancel: (jobId: number) => void;
  onReplace: (job: CopyJobSnapshot) => void;
  onDismiss: (jobId: number) => void;
  onRetry?: (jobId: number, onlyFailed?: boolean) => void;
  onPause?: (jobId: number) => void;
  onResume?: (jobId: number) => void;
  pendingCancels?: ReadonlySet<number>;
  cancelErrors?: Readonly<Record<number, string>>;
  pendingActions?: ReadonlySet<number>;
  actionErrors?: Readonly<Record<number, string>>;
  liveError?: string | null;
  snapshotError?: string | null;
  onRefresh?: () => void;
}

function stateGlyph(state: CopyJobSnapshot["state"]): string {
  switch (state) {
    case "done":
      return "✓";
    case "failed":
    case "error":
      return "✕";
    case "cancelled":
      return "–";
    case "paused":
      return "⏸";
    case "retrying":
      return "↻";
    default:
      return "↑";
  }
}

function sourceSummary(job: CopyJobSnapshot): string | null {
  const names = job.request.names;
  if (names.length === 1) return names[0];
  if (names.length > 1) return `${names.length} items`;
  return null;
}

function formatRetryingStatus(job: CopyJobSnapshot, nowMs: number): string {
  const headParts: string[] = ["Reconnecting…"];
  if (job.attempt !== undefined && job.attempt > 0) {
    headParts.push(
      job.maxAttempts !== undefined && job.maxAttempts > 0
        ? `attempt ${job.attempt}/${job.maxAttempts}`
        : `attempt ${job.attempt}`,
    );
  }
  if (typeof job.nextRetryAtMs === "number") {
    const secs = Math.max(0, Math.ceil((job.nextRetryAtMs - nowMs) / 1000));
    headParts.push(secs > 0 ? `in ${secs}s` : "retrying now");
  }

  let resumePart: string | null = null;
  const resumedOffset =
    typeof job.resumedBytes === "number" && job.resumedBytes > 0
      ? job.resumedBytes
      : typeof job.bytesTransferred === "number" && job.bytesTransferred > 0
        ? job.bytesTransferred
        : undefined;
  if (resumedOffset !== undefined) {
    resumePart =
      typeof job.totalBytes === "number" && job.totalBytes > 0
        ? `resuming at ${formatSize(resumedOffset)} / ${formatSize(job.totalBytes)}`
        : `resuming at ${formatSize(resumedOffset)}`;
  }

  const head = headParts.join(" ");
  return resumePart ? `${head} — ${resumePart}` : head;
}

export function TransferQueue({
  jobs,
  nameFor,
  onCancel,
  onReplace,
  onDismiss,
  onRetry,
  onPause,
  onResume,
  pendingCancels,
  cancelErrors,
  pendingActions,
  actionErrors,
  liveError,
  snapshotError,
  onRefresh,
}: TransferQueueProps) {
  const hasRetryCountdown = jobs.some(
    (job) => job.state === "retrying" && typeof job.nextRetryAtMs === "number",
  );
  const [nowMs, setNowMs] = useState(() => Date.now());

  useEffect(() => {
    if (!hasRetryCountdown) return;
    setNowMs(Date.now());
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 1000);
    return () => window.clearInterval(timer);
  }, [hasRetryCountdown]);

  if (jobs.length === 0 && !liveError && !snapshotError) return null;
  return (
    <>
    {liveError && <div className="status-error" role="status">{liveError}</div>}
    {snapshotError && (
      <div className="status-error" role="alert">
        {snapshotError}{" "}
        {onRefresh && <button type="button" className="queue-btn" onClick={onRefresh}>Retry queue refresh</button>}
      </div>
    )}
    <div className="browser-queue" role="list" aria-label="Copy queue">
      {jobs.map((job) => {
        const dstName = nameFor(job.request.dstTarget);
        const dstDisplay = `${dstName}:${job.request.dstDir}`;
        const source = sourceSummary(job);
        const labelAlreadyHasDest = source === null && job.label.includes(" → ");
        const displaySource = source ?? job.label;
        const fullTitle = labelAlreadyHasDest
          ? job.label
          : `${displaySource} → ${dstDisplay}`;
        const failedCount = job.failedItems?.length ?? 0;
        const isActionBusy = Boolean(pendingActions?.has(job.id));
        const isCancelling = Boolean(pendingCancels?.has(job.id));
        const hasResumed = typeof job.resumedBytes === "number" && job.resumedBytes > 0;
        const isFailed = isFailedJobState(job.state);
        return (
          <div
            key={job.id}
            className={`browser-queue-row state-${job.state}`}
            role="listitem"
            data-testid={`queue-row-${job.id}`}
            data-state={job.state}
          >
            <span className={`queue-glyph ${job.state}`} aria-hidden="true">
              {stateGlyph(job.state)}
            </span>
            <span className="queue-label" title={fullTitle}>
              {labelAlreadyHasDest ? (
                job.label
              ) : (
                <>
                  {displaySource} <span className="queue-arrow">→</span> {dstDisplay}
                </>
              )}
            </span>
            {(job.state === "running" || job.state === "queued") && (
              <span className="queue-progress">
                <span
                  className="queue-bar"
                  role="progressbar"
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={Math.round(job.pct)}
                >
                  <span className="queue-bar-fill" style={{ width: `${Math.max(0, Math.min(100, job.pct))}%` }} />
                </span>
                <span className="queue-pct">{Math.round(job.pct)}%</span>
                {hasResumed && (
                  <span
                    className="queue-badge queue-badge-resumed"
                    title={`Resumed ${formatSize(job.resumedBytes!)} from prior attempt`}
                  >
                    Resumed
                  </span>
                )}
                {job.state === "running" && job.rate !== "" && (
                  <span className="queue-rate">{job.rate}</span>
                )}
                {job.state === "running" && job.file !== "" && (
                  <span className="queue-file">{job.file}</span>
                )}
                {cancelErrors?.[job.id] && <span className="queue-error" role="alert">Couldn't cancel: {cancelErrors[job.id]}</span>}
                {actionErrors?.[job.id] && <span className="queue-error" role="alert">{actionErrors[job.id]}</span>}
                {onPause && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-pause"
                    disabled={isActionBusy || isCancelling}
                    onClick={() => onPause(job.id)}
                  >
                    Pause
                  </button>
                )}
                <button type="button" className="queue-btn" disabled={isCancelling} onClick={() => onCancel(job.id)}>
                  {isCancelling ? "Cancelling…" : cancelErrors?.[job.id] ? "Retry cancel" : "Cancel"}
                </button>
              </span>
            )}
            {job.state === "retrying" && (
              <span className="queue-retrying">
                <span
                  className="queue-bar"
                  role="progressbar"
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={Math.round(job.pct)}
                >
                  <span className="queue-bar-fill queue-bar-retrying" style={{ width: `${Math.max(0, Math.min(100, job.pct))}%` }} />
                </span>
                <span className="queue-retry-status" role="status" title={formatRetryingStatus(job, nowMs)}>
                  {formatRetryingStatus(job, nowMs)}
                </span>
                {cancelErrors?.[job.id] && <span className="queue-error" role="alert">Couldn't cancel: {cancelErrors[job.id]}</span>}
                {actionErrors?.[job.id] && <span className="queue-error" role="alert">{actionErrors[job.id]}</span>}
                {onPause && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-pause"
                    disabled={isActionBusy || isCancelling}
                    onClick={() => onPause(job.id)}
                  >
                    Pause
                  </button>
                )}
                <button type="button" className="queue-btn" disabled={isCancelling} onClick={() => onCancel(job.id)}>
                  {isCancelling ? "Cancelling…" : cancelErrors?.[job.id] ? "Retry cancel" : "Cancel"}
                </button>
              </span>
            )}
            {job.state === "paused" && (
              <span className="queue-paused">
                <span
                  className="queue-bar"
                  role="progressbar"
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={Math.round(job.pct)}
                >
                  <span className="queue-bar-fill queue-bar-paused" style={{ width: `${Math.max(0, Math.min(100, job.pct))}%` }} />
                </span>
                <span className="queue-pct">{Math.round(job.pct)}%</span>
                <span className="queue-paused-label">Paused</span>
                {hasResumed && (
                  <span
                    className="queue-badge queue-badge-resumed"
                    title={`Resumed ${formatSize(job.resumedBytes!)} from prior attempt`}
                  >
                    Resumed
                  </span>
                )}
                {cancelErrors?.[job.id] && <span className="queue-error" role="alert">Couldn't cancel: {cancelErrors[job.id]}</span>}
                {actionErrors?.[job.id] && <span className="queue-error" role="alert">{actionErrors[job.id]}</span>}
                {onResume && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-resume"
                    disabled={isActionBusy || isCancelling}
                    onClick={() => onResume(job.id)}
                  >
                    Resume
                  </button>
                )}
                <button type="button" className="queue-btn" disabled={isCancelling} onClick={() => onCancel(job.id)}>
                  {isCancelling ? "Cancelling…" : cancelErrors?.[job.id] ? "Retry cancel" : "Cancel"}
                </button>
              </span>
            )}
            {job.state === "done" && (
              <span className="queue-done">
                Done
                {job.verified === "end_to_end" && (
                  <span
                    className="queue-badge queue-badge-verified"
                    aria-label="Verified end-to-end"
                    title="End-to-end checksum verified"
                  >
                    ✓ Verified
                  </span>
                )}
                {hasResumed && (
                  <span
                    className="queue-badge queue-badge-resumed"
                    title={`Resumed ${formatSize(job.resumedBytes!)} from prior attempt`}
                  >
                    Resumed ({formatSize(job.resumedBytes!)})
                  </span>
                )}
                {job.skipped > 0 && <span className="queue-skipped"> · {job.skipped} skipped</span>}
                {actionErrors?.[job.id] && <span className="queue-error" role="alert">{actionErrors[job.id]}</span>}
                {failedCount > 0 && onRetry && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-retry"
                    disabled={isActionBusy}
                    onClick={() => onRetry(job.id, true)}
                  >
                    Retry {failedCount} failed
                  </button>
                )}
                <button type="button" className="queue-btn" onClick={() => onDismiss(job.id)}>
                  Dismiss
                </button>
              </span>
            )}
            {isFailed && (
              <span className="queue-failed">
                <span className="queue-error" title={job.error ?? ""}>
                  {job.error ?? "Failed"}
                </span>
                {actionErrors?.[job.id] && <span className="queue-error" role="alert">{actionErrors[job.id]}</span>}
                {job.kind === "exists" && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-replace"
                    onClick={() => onReplace(job)}
                  >
                    Replace
                  </button>
                )}
                {failedCount > 0 && onRetry && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-retry"
                    disabled={isActionBusy}
                    onClick={() => onRetry(job.id, true)}
                  >
                    Retry {failedCount} failed
                  </button>
                )}
                {onRetry && job.kind !== "exists" && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-retry"
                    disabled={isActionBusy}
                    onClick={() => onRetry(job.id, false)}
                  >
                    Retry
                  </button>
                )}
                <button type="button" className="queue-btn" onClick={() => onDismiss(job.id)}>
                  Dismiss
                </button>
              </span>
            )}
            {job.state === "cancelled" && (
              <span className="queue-cancelled">
                Cancelled
                {job.error && job.error !== "Cancelled" && (
                  <span className="queue-error" role="alert" title={job.error}>
                    {job.error}
                  </span>
                )}
                {actionErrors?.[job.id] && <span className="queue-error" role="alert">{actionErrors[job.id]}</span>}
                {failedCount > 0 && onRetry && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-retry"
                    disabled={isActionBusy}
                    onClick={() => onRetry(job.id, true)}
                  >
                    Retry {failedCount} failed
                  </button>
                )}
                {onRetry && (
                  <button
                    type="button"
                    className="queue-btn queue-btn-retry"
                    disabled={isActionBusy}
                    onClick={() => onRetry(job.id, false)}
                  >
                    Retry
                  </button>
                )}
                <button type="button" className="queue-btn" onClick={() => onDismiss(job.id)}>
                  Dismiss
                </button>
              </span>
            )}
          </div>
        );
      })}
    </div>
    </>
  );
}
