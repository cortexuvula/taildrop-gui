import { useState, useEffect, useCallback, useRef, useId } from "react";
import { Sidebar } from "./components/Sidebar";
import { DropZone } from "./components/DropZone";
import { TransferHistory } from "./components/TransferHistory";
import { Settings } from "./components/Settings";
import { DebugPanel } from "./components/DebugPanel";
import { StagingRecovery } from "./components/StagingRecovery";
import { TwoPaneView } from "./components/browser/TwoPaneView";
import { ToastProvider, useToast, type ToastAction } from "./components/ToastProvider";
import { useTailscale, type SendErrorInfoLike } from "./hooks/useTailscale";
import { useUpdater } from "./hooks/useUpdater";
import { useReceipts } from "./hooks/useReceipts";
import { logger } from "./lib/logger";
import "./App.css";

function App() {
  const toast = useToast();
  const onSendError = useCallback(
    (info: SendErrorInfoLike) => {
      // [DEBUG-TOAST] link 2: did App's onSendError callback actually run?
      logger.debug("App", "onSendError callback RUN, calling toast.error:", info);
      const title =
        info.direction === "sent"
          ? `Send failed: ${info.filename}`
          : `Couldn't receive ${info.filename}`;
      toast.error(title, info.error);
    },
    [toast],
  );

  const {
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
    beginFrontendDrain: drainTransfers,
    cancelFrontendDrain: resumeTransfers,
    flushTransferPersistence,
  } = useTailscale({ onSendError });

  // TD-05: durable receipt state — events + replay + recovery actions
  const {
    beginFrontendDrain: drainReceipts,
    cancelFrontendDrain: resumeReceipts,
    receipts,
    stagingDirs,
    stagingOps,
    stagingOpErrors,
    recoverStaging,
    discardStaging,
    clearStagingOpError,
    retryInbox,
    showInFolder,
  } = useReceipts({ settings, incomingBridgeRef });

  const beginFrontendDrain = useCallback(async () => {
    await Promise.all([drainTransfers(), drainReceipts()]);
  }, [drainTransfers, drainReceipts]);
  const cancelFrontendDrain = useCallback(() => {
    resumeTransfers();
    resumeReceipts();
  }, [resumeTransfers, resumeReceipts]);
  const updater = useUpdater({ beginFrontendDrain, cancelFrontendDrain, flushTransferPersistence });
  const updateToastId = useRef<string | null>(null);
  const [manualCheckCount, setManualCheckCount] = useState(0);
  const checkUpdates = useCallback(async () => {
    const result = await updater.check();
    // A fast check can settle back to the same status in one React batch.
    // Explicit checks must still restore a notification the user dismissed.
    setManualCheckCount((count) => count + 1);
    return result;
  }, [updater.check]);

  const previousUpdateStatus = useRef(updater.status);
  // Drive a single persistent toast through the update lifecycle:
  // available → downloading → ready, retaining a retry on failed operations.
  useEffect(() => {
    const id = updateToastId.current;
    const entering = previousUpdateStatus.current !== updater.status;
    previousUpdateStatus.current = updater.status;
    const upsert = (title: string, message: string, action?: ToastAction) => {
      if (id) {
        toast.update(id, { title, message, action });
      } else {
        const createdId = toast.info(title, message, {
          durationMs: 0,
          action,
          onDismiss: () => {
            if (updateToastId.current === createdId) updateToastId.current = null;
          },
        });
        updateToastId.current = createdId;
      }
    };
    if (updater.status === "available") {
      upsert(
        `TailDrop ${updater.version} is available`,
        "Click to download and install the update.",
        { label: "Download & Install", onClick: () => void updater.download() },
      );
    } else if (updater.status === "downloading") {
      const message = updater.progress === undefined ? "Downloading update…" : `${updater.progress}%`;
      if (entering) upsert("Downloading update…", message);
      else toast.update(id, { title: "Downloading update…", message, action: undefined });
    } else if (updater.status === "draining") {
      upsert("Waiting for transfers…", updater.activeCount === undefined
        ? "Finishing accepted transfers before updating." : `${updater.activeCount} active operations remaining.`,
        { label: "Cancel update", onClick: () => void updater.cancelDrain() });
    } else if (updater.status === "downloaded") {
      upsert("Update downloaded", "Ready to install.", { label: "Install update", onClick: () => void updater.apply() });
    } else if (updater.status === "applying" || updater.status === "relaunching") {
      upsert(updater.status === "applying" ? "Installing update…" : "Relaunching TailDrop…", "Please wait.");
    } else if (updater.status === "ready") {
      upsert(
        `Update ready — ${updater.version}`,
        "Relaunch to finish installing.",
        { label: "Relaunch now", onClick: () => void updater.install() },
      );
    } else if (updater.status === "error" &&
               (id || updater.errorStep === "download" || updater.errorStep === "apply" || updater.errorStep === "relaunch")) {
      const retry = updater.errorStep === "relaunch" ? updater.install
        : updater.errorStep === "apply" ? updater.apply
        : updater.errorStep === "download" ? updater.download : checkUpdates;
      upsert(
        updater.errorStep === "relaunch" ? "Couldn't relaunch TailDrop"
          : updater.errorStep === "apply" ? "Couldn't install update"
          : updater.errorStep === "download" ? "Couldn't download update" : "Couldn't check for updates",
        updater.error ?? "Please try again.",
        { label: "Retry", onClick: () => void retry() },
      );
    } else if (updater.status === "idle") {
      if (id) {
        toast.dismiss(id);
        updateToastId.current = null;
      }
    }
  }, [updater.status, updater.progress, updater.version, updater.error, updater.errorStep,
      checkUpdates, manualCheckCount, updater.download, updater.install, updater.apply, updater.cancelDrain, updater.activeCount, toast]);

  // Mount-time diagnostic: one summary log (not per-render noise).
  // Intentionally empty deps — we only want this on first mount.
  useEffect(() => {
    logger.debug("App", "started — online peers:", peers.filter((p) => p.online && !p.is_self).length);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Bug #5: store only the ID, derive the peer object from current peers
  // so it stays in sync when peers refresh (online/offline, IP changes, etc.)
  const [selectedPeerId, setSelectedPeerId] = useState<string | null>(null);
  const [seedSelectionRevision, setSeedSelectionRevision] = useState(0);
  const selectedPeer = selectedPeerId
    ? visiblePeers.find((p) => p.id === selectedPeerId) ?? null
    : null;

  // Browser M1: "Send / Files" view switch in the main column. The Files
  // view owns its own hooks (hosts/panes/transfers), mounts lazily on first
  // visit, and stays mounted (hidden) across tab switches so pane state and
  // SSH probes are preserved.
  const [view, setView] = useState<"send" | "files">("send");
  const [hasOpenedFiles, setHasOpenedFiles] = useState(false);

  const [showSettings, setShowSettings] = useState(false);
  const [showDebug, setShowDebug] = useState(false);
  // Review dialog for staging recovery — opened explicitly, never auto-opened.
  const [reviewOpen, setReviewOpen] = useState(false);
  const sendTabRef = useRef<HTMLButtonElement>(null);
  const filesTabRef = useRef<HTMLButtonElement>(null);
  const viewId = useId();
  const selectView = (next: "send" | "files") => {
    if (next === "files") setHasOpenedFiles(true);
    setView(next);
  };
  const navigateTabs = (event: React.KeyboardEvent) => {
    let next: "send" | "files";
    if (event.key === "Home") next = "send";
    else if (event.key === "End") next = "files";
    else if (event.key === "ArrowLeft" || event.key === "ArrowRight") next = view === "send" ? "files" : "send";
    else return;
    event.preventDefault();
    selectView(next);
    (next === "send" ? sendTabRef : filesTabRef).current?.focus();
  };

  // Staging recovery state — derived, null-safe. Groups keep their distinct
  // full backend paths as identity (no collapsing of look-alike file sets).
  const stagingDirList = stagingDirs?.dirs ?? [];
  const stagingDirCount = stagingDirList.length;

  return (
    <div className="app">
      <Sidebar
        peers={visiblePeers}
        totalPeerCount={peers.filter((p) => !p.is_self).length}
        selectedPeer={selectedPeer}
        onSelectPeer={(peer) => {
          setSelectedPeerId((prev) => (prev === peer.id ? null : peer.id));
          setSeedSelectionRevision((revision) => revision + 1);
        }}
        incomingCount={incomingFiles.length}
        onShowSettings={() => setShowSettings(true)}
        onShowDebug={import.meta.env.DEV ? () => setShowDebug(true) : undefined}
      />

      <div className={`main ${incomingFiles.length > 0 || transfers.some(t => t.status === "sending" || t.status === "receiving" || t.status === "pending") ? "has-activity" : ""}`}>
        <div className="view-switch" role="tablist" aria-label="Main view" onKeyDown={navigateTabs}>
          <button
            ref={sendTabRef}
            type="button"
            role="tab"
            id={`${viewId}-send-tab`}
            aria-controls={`${viewId}-send-panel`}
            tabIndex={view === "send" ? 0 : -1}
            aria-selected={view === "send"}
            className={view === "send" ? "active" : ""}
            onClick={() => selectView("send")}
          >
            Send
          </button>
          <button
            ref={filesTabRef}
            type="button"
            role="tab"
            id={`${viewId}-files-tab`}
            aria-controls={`${viewId}-files-panel`}
            tabIndex={view === "files" ? 0 : -1}
            aria-selected={view === "files"}
            className={view === "files" ? "active" : ""}
            onClick={() => selectView("files")}
          >
            Files
          </button>
        </div>

        <div className="view-panel" role="tabpanel" id={`${viewId}-files-panel`} aria-labelledby={`${viewId}-files-tab`} hidden={view !== "files"}>
        {hasOpenedFiles && (
          <TwoPaneView
            hidden={view !== "files"}
            seedSelectionRevision={seedSelectionRevision}
            seedPeer={
              selectedPeer
                ? {
                    id: selectedPeer.id,
                    hostname: selectedPeer.hostname,
                    dns_name: selectedPeer.dns_name,
                    ips: selectedPeer.ips,
                  }
                : null
            }
          />
        )}
        </div>

        <div className="view-panel" role="tabpanel" id={`${viewId}-send-panel`} aria-labelledby={`${viewId}-send-tab`} hidden={view !== "send"}>
        {view === "send" && (
        <>
        {pollError && (
          <div className="poll-error-banner" role="alert">
            <span className="poll-error-icon" aria-hidden="true">⚠</span>
            <div>
              <strong>Can’t check for incoming files</strong>
              <div className="poll-error-detail">{pollError}</div>
              <div className="poll-error-hint">
                Make sure Tailscale is running and your save directory is reachable.
              </div>
            </div>
          </div>
        )}
        {stagingDirCount > 0 && (
          <div className="recovery-notice" role="status">
            <span className="recovery-notice-icon" aria-hidden="true">⚠</span>
            <div className="recovery-notice-body">
              <div className="recovery-notice-title">Files need attention</div>
              <div className="recovery-notice-detail">
                {stagingDirCount === 1
                  ? "1 recovery group contains files that may be incomplete."
                  : `${stagingDirCount} recovery groups contain files that may be incomplete.`}
              </div>
            </div>
            <button
              type="button"
              className="btn-review"
              onClick={() => setReviewOpen(true)}
              aria-haspopup="dialog"
            >
              Review
            </button>
          </div>
        )}

        {loading ? (
          <div className="loading-state">
            <div className="spinner" />
            <p>Connecting to Tailscale...</p>
          </div>
        ) : error ? (
          <div className="error-state">
            <div className="error-icon">⚠</div>
            <p>Could not connect to Tailscale</p>
            <p className="error-detail">{error}</p>
            <p className="error-hint">
              Make sure Tailscale is running and you have permission to access
              the local API socket.
            </p>
          </div>
        ) : (
          <DropZone
            selectedPeer={selectedPeer}
            onSendFiles={sendFile}
            peers={visiblePeers}
          />
        )}

        <TransferHistory
          transfers={transfers}
          incomingFiles={incomingFiles}
          receipts={receipts}
          onAcceptFile={acceptFile}
          onShowInFolder={showInFolder}
          onRetryInbox={retryInbox}
          onRecoverStaging={recoverStaging}
          stagingDirs={stagingDirList}
          stagingOps={stagingOps}
          stagingOpErrors={stagingOpErrors}
        />

        {reviewOpen && (
          <StagingRecovery
            dirs={stagingDirList}
            busy={stagingOps}
            errors={stagingOpErrors}
            onRecover={recoverStaging}
            onDiscard={discardStaging}
            onClearError={clearStagingOpError}
            onClose={() => setReviewOpen(false)}
            restoreFocusFallbackRef={sendTabRef}
          />
        )}
        </>
        )}
        </div>
      </div>

      {showSettings && (
        <Settings
          settings={settings}
          allPeers={peers}
          onUpdate={updateSettings}
          onClose={() => setShowSettings(false)}
          updater={{ ...updater, check: checkUpdates }}
          saveDirError={saveDirError}
        />
      )}

      {showDebug && (
        <DebugPanel
          peers={peers}
          onClose={() => setShowDebug(false)}
        />
      )}
    </div>
  );
}

export default function AppWithToast() {
  return (
    <ToastProvider>
      <App />
    </ToastProvider>
  );
}
