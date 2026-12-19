import { useEffect, useRef, useState } from "react";
import type {
  TransferRecord,
  IncomingFile,
  TransferReceipt,
  StagingRecoveryDir,
  RetryInboxRequest,
} from "../types";
import type { StagingOps, StagingOpErrors } from "../hooks/useReceipts";
import { formatTime, formatSize, shortenError, statusIcon, getStatusLabel } from "../lib/format";
import { toErrorMsg } from "../lib/toErrorMsg";

interface TransferHistoryProps {
  transfers: TransferRecord[];
  incomingFiles: IncomingFile[];
  receipts: TransferReceipt[];
  onAcceptFile: (name: string) => void;
  onShowInFolder?: (path: string) => void | Promise<void>;
  onRetryInbox?: (req: RetryInboxRequest) => void | Promise<void>;
  onRecoverStaging?: (path: string) => void | Promise<void>;
  onRetrySend?: (transferId: string) => void | Promise<void>;
  onCancelSend?: (transferId: string) => void | Promise<void>;
  stagingDirs?: StagingRecoveryDir[];
  stagingOps?: StagingOps;
  stagingOpErrors?: StagingOpErrors;
}

export function TransferHistory({
  transfers,
  incomingFiles,
  receipts,
  onAcceptFile,
  onShowInFolder,
  onRetryInbox,
  onRecoverStaging,
  onRetrySend,
  onCancelSend,
  stagingDirs = [],
  stagingOps = {},
  stagingOpErrors = {},
}: TransferHistoryProps) {
  const inFlightRef = useRef(new Set<string>());
  const mountedRef = useRef(true);
  const [pending, setPending] = useState<Record<string, boolean>>({});
  const [actionErrors, setActionErrors] = useState<Record<string, string | undefined>>({});
  useEffect(() => {
    mountedRef.current = true;
    return () => { mountedRef.current = false; };
  }, []);
  const runAction = async (id: string, action: () => void | Promise<void>) => {
    if (inFlightRef.current.has(id)) return;
    inFlightRef.current.add(id);
    setPending((prev) => ({ ...prev, [id]: true }));
    setActionErrors((prev) => ({ ...prev, [id]: undefined }));
    try {
      await action();
    } catch (e) {
      if (mountedRef.current) setActionErrors((prev) => ({ ...prev, [id]: toErrorMsg(e) }));
    } finally {
      inFlightRef.current.delete(id);
      if (mountedRef.current) setPending((prev) => ({ ...prev, [id]: false }));
    }
  };

  // Reserve identity matches first, then consume legacy path matches one-to-one.
  // Filenames cannot identify a receive: collisions and repeated names are valid.
  const matchedTransfers = new Set<string>();
  const matchedReceipts = new Set<string>();
  const completedReceives = transfers.filter((t) =>
    t.direction === "received" && (t.status === "success" || t.status === "error"),
  );
  for (const t of completedReceives) {
    const receipt = t.receiveId && receipts.find((r) => !matchedReceipts.has(r.id) && r.receiveId === t.receiveId);
    if (receipt) {
      matchedTransfers.add(t.id);
      matchedReceipts.add(receipt.id);
    }
  }
  for (const t of completedReceives) {
    if (matchedTransfers.has(t.id) || !t.savedPath) continue;
    const receipt = receipts.find((r) => !r.receiveId && !matchedReceipts.has(r.id) && r.savedPath === t.savedPath);
    if (receipt) {
      matchedTransfers.add(t.id);
      matchedReceipts.add(receipt.id);
    }
  }
  const allItems = [
    ...transfers.filter((t) => !matchedTransfers.has(t.id)).map((t) => ({ ...t, type: "transfer" as const })),
    ...receipts.map((r) => ({ ...r, type: "receipt" as const })),
  ].sort((a, b) => b.timestamp - a.timestamp);

  return (
    <div className="transfer-panel" aria-live="polite" aria-label="Transfers">
      <div className="transfer-header">
        <h3>Transfers</h3>
      </div>

      {incomingFiles.length > 0 && (
        <div className="incoming-section">
          <div className="section-label">Incoming Files</div>
          {incomingFiles.map((file) => (
            <div key={file.name} className="incoming-item">
              <div className="incoming-info">
                <span className="incoming-name" style={{ whiteSpace: "normal", overflowWrap: "anywhere", overflow: "visible" }}>{file.name}</span>
                <span className="incoming-size">{formatSize(file.size)}</span>
              </div>
              <button
                className="btn-accept"
                onClick={() => { onAcceptFile(file.name); }}
                aria-label={`Accept ${file.name}`}
              >
                Accept
              </button>
            </div>
          ))}
        </div>
      )}

      <div className="transfer-list">
        {allItems.length === 0 && incomingFiles.length === 0 && (
          <div className="empty-state">No transfers yet</div>
        )}
        {allItems.map((item) => {
          if (item.type === "transfer") {
            const t = item;
            const hasByteProgress =
              typeof t.bytesSent === "number" &&
              typeof t.totalBytes === "number" &&
              t.totalBytes > 0;
            const showProgress =
              t.status === "sending" &&
              (typeof t.progress === "number" || hasByteProgress);
            const pct = showProgress
              ? Math.max(
                  0,
                  Math.min(
                    100,
                    Math.round(
                      typeof t.progress === "number"
                        ? t.progress
                        : hasByteProgress
                          ? ((t.bytesSent ?? 0) / t.totalBytes!) * 100
                          : 0,
                    ),
                  ),
                )
              : 0;
            const canCancel =
              t.direction === "sent" &&
              (t.status === "pending" || t.status === "sending") &&
              Boolean(onCancelSend);
            const canRetry =
              t.direction === "sent" &&
              (t.status === "error" || t.status === "cancelled") &&
              Boolean(t.filePath && t.peerId && onRetrySend);
            const cancelActionId = `cancel-${t.id}`;
            const retryActionId = `retry-${t.id}`;
            const transferActionError =
              actionErrors[retryActionId] ?? actionErrors[cancelActionId];
            return (
              <div key={`transfer-${t.id}`} className={`transfer-item ${t.status}`}>
                <span className={`transfer-status ${t.status}`}>
                  {statusIcon(t.status)}
                </span>
                <div className="transfer-info">
                  <div className="transfer-filename">{t.filename}</div>
                  <div className="transfer-meta">
                    {getStatusLabel(t.status)} · {t.direction === "sent" ? "→" : "←"}{" "}
                    {t.peerName && t.peerName !== "incoming"
                      ? t.peerName
                      : "Sender unavailable"}{" "}
                    · {formatTime(t.timestamp)}
                  </div>
                  {showProgress && (
                    <div className="transfer-progress">
                      <span
                        className="transfer-progress-bar"
                        role="progressbar"
                        aria-valuemin={0}
                        aria-valuemax={100}
                        aria-valuenow={pct}
                        aria-label={`Sending ${t.filename}`}
                      >
                        <span
                          className="transfer-progress-fill"
                          style={{ width: `${pct}%` }}
                        />
                      </span>
                      <span className="transfer-progress-text">
                        {hasByteProgress
                          ? `${formatSize(t.bytesSent!)} / ${formatSize(t.totalBytes!)} (${pct}%)`
                          : `${pct}%`}
                      </span>
                    </div>
                  )}
                  {t.status === "sending" && t.attempt !== undefined && t.attempt > 1 && (
                    <div className="transfer-retry-note" role="status">
                      Retrying (attempt {t.attempt}
                      {t.maxAttempts ? `/${t.maxAttempts}` : ""})…
                    </div>
                  )}
                  {t.error && <div className="transfer-error" title={t.error}>{shortenError(t.error)}</div>}
                  {(canCancel || canRetry) && (
                    <div className="transfer-actions">
                      {canCancel && onCancelSend && (
                        <button
                          type="button"
                          className="btn-cancel-send"
                          onClick={() => {
                            void runAction(cancelActionId, () => onCancelSend(t.id));
                          }}
                          disabled={pending[cancelActionId]}
                          aria-busy={pending[cancelActionId] || undefined}
                          aria-label={`Cancel ${t.filename}`}
                        >
                          Cancel
                        </button>
                      )}
                      {canRetry && onRetrySend && (
                        <button
                          type="button"
                          className="btn-retry"
                          onClick={() => {
                            void runAction(retryActionId, () => onRetrySend(t.id));
                          }}
                          disabled={pending[retryActionId]}
                          aria-busy={pending[retryActionId] || undefined}
                          aria-label={`Retry sending ${t.filename}`}
                        >
                          Retry
                        </button>
                      )}
                    </div>
                  )}
                  {transferActionError && (
                    <div className="transfer-error" role="alert">
                      {transferActionError}
                    </div>
                  )}
                </div>
              </div>
            );
          } else {
            const r = item;
            const statusClass = r.status === "saved" ? "success" : r.status === "failed" ? "error" : "salvaged";
            const icon = r.status === "saved" ? "✓" : r.status === "failed" ? "✗" : "⚠";
            const label = r.status === "saved" ? "Saved" : r.status === "failed" ? "Failed" : "Salvaged";
            const sender = r.peerName && r.peerName !== "incoming" ? r.peerName : "Sender unavailable";
            const stagingPath = r.recovery?.kind === "staging" ? r.recovery.stagingPath : undefined;
            const stagingBusy = stagingPath ? stagingOps[stagingPath] : undefined;
            const actionError = actionErrors[r.id] ?? (stagingPath ? stagingOpErrors[stagingPath] : undefined);

            return (
              <div key={`receipt-${r.id}`} className={`transfer-item ${statusClass}`}>
                <span className={`transfer-status ${statusClass}`}>{icon}</span>
                <div className="transfer-info">
                  <div className="transfer-filename">{r.savedName}</div>
                  <div className="transfer-meta">
                    {label} · ← {sender} · {formatTime(r.timestamp)}
                  </div>
                  {r.status === "saved" && onShowInFolder && (
                    <button
                      className="btn-link btn-show-folder"
                      onClick={() => { void runAction(r.id, () => onShowInFolder(r.savedPath)); }}
                      disabled={pending[r.id]}
                      aria-busy={pending[r.id] || undefined}
                      aria-label={`Show ${r.savedName} in folder`}
                    >
                      Show in folder
                    </button>
                  )}
                  {r.status === "saved" && r.error && (
                    <div className="transfer-warning" title={r.error}>
                      ⚠ {shortenError(r.error)}
                    </div>
                  )}
                  {r.status === "salvaged" && (
                    <div className="transfer-warning" title="Recovered from staging; download may be incomplete">
                      ⚠ Unverified recovery — check file integrity
                    </div>
                  )}
                  {r.status === "failed" && r.error && (
                    <div className="transfer-error" title={r.error}>{shortenError(r.error)}</div>
                  )}
                  {r.status === "failed" && r.recovery && (
                    <div className="transfer-actions">
                      {r.recovery.kind === "inbox" && onRetryInbox && canRetryInboxReceipt(r, receipts, incomingFiles) && (
                        <button
                          className="btn-retry"
                          onClick={() => {
                            void runAction(r.id, () =>
                              onRetryInbox({
                                receiptId: r.id,
                                filename: r.filename,
                                landingId: r.landingId,
                              }),
                            );
                          }}
                          disabled={pending[r.id]}
                          aria-busy={pending[r.id] || undefined}
                          aria-label={`Retry ${r.filename}`}
                        >
                          Retry from inbox
                        </button>
                      )}
                      {r.recovery.kind === "staging" && onRecoverStaging && stagingDirs.some((dir) => dir.path === stagingPath) && (() => {
                        const rec = r.recovery;
                        return rec && rec.kind === "staging" ? (
                          <button
                            className="btn-recover"
                            onClick={() => { void runAction(r.id, () => onRecoverStaging(rec.stagingPath)); }}
                            disabled={pending[r.id] || stagingBusy !== undefined}
                            aria-busy={pending[r.id] || stagingBusy !== undefined || undefined}
                            aria-label={`Recover ${r.filename} from staging`}
                          >
                            {stagingBusy === "recovering" ? "Recovering…" : stagingBusy === "discarding" ? "Discarding…" : "Recover from staging"}
                          </button>
                        ) : null;
                      })()}
                    </div>
                  )}
                  {actionError && <div className="transfer-error" role="alert">{actionError}</div>}
                </div>
              </div>
            );
          }
        })}
      </div>
    </div>
  );
}

/**
 * Audit Bug #23: "Retry from inbox" is shown ONLY while the failed receipt's
 * exact arrival is still unresolved AND present (unsuperseded) in `incomingFiles`.
 */
function canRetryInboxReceipt(
  r: TransferReceipt,
  receipts: TransferReceipt[],
  incomingFiles: IncomingFile[],
): boolean {
  if (r.status !== "failed" || r.recovery?.kind !== "inbox" || !r.landingId) return false;
  const resolved = receipts.some(
    (other) =>
      other.status === "saved" &&
      (r.landingId
        ? other.landingId === r.landingId
        : other.filename === r.filename && other.seq > r.seq),
  );
  if (resolved) return false;
  const match = incomingFiles.find((f) => f.name === r.filename);
  if (!match) return false;
  return match.landingId === r.landingId;
}
