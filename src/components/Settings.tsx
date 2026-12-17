import { useState, useEffect, useCallback, useRef } from "react";
import { enable, disable, isEnabled } from "@tauri-apps/plugin-autostart";
import { open } from "@tauri-apps/plugin-dialog";
import { getVersion } from "@tauri-apps/api/app";
import { useToast } from "./ToastProvider";
import { useModalWithLabel } from "../hooks/useModal";
import { logger } from "../lib/logger";
import { toErrorMsg } from "../lib/toErrorMsg";
import { ToggleSwitch } from "./ToggleSwitch";
import type { UseUpdaterApi, UpdateCheckResult } from "../hooks/useUpdater";
import type { Peer, AppSettings } from "../types";

interface SettingsProps {
  settings: AppSettings;
  allPeers: Peer[];
  onUpdate: (update: Partial<AppSettings>) => void;
  onClose: () => void;
  updater: UseUpdaterApi;
  saveDirError?: string | null;
}

interface AutoStartState {
  status: "loading" | "ready" | "unavailable";
  enabled: boolean;
  error?: string;
  retryEnabled?: boolean;
}

const OS_ICON: Record<string, string> = {
  windows: "🪟",
  macos: "🍎",
  darwin: "🍎",
  ios: "🍎",
  linux: "🐧",
  android: "🤖",
};

function getOsIcon(os: string): string {
  const lower = os.toLowerCase();
  for (const [key, icon] of Object.entries(OS_ICON)) {
    if (lower.includes(key)) return icon;
  }
  return "💻";
}

function deviceMatches(peer: Peer, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return (
    peer.display_name.toLowerCase().includes(q) ||
    peer.hostname.toLowerCase().includes(q) ||
    peer.os.toLowerCase().includes(q) ||
    peer.ips.some((ip) => ip.includes(q))
  );
}

const ABSOLUTE_SAVE_DIR_RE = /^(?:\/|~(?:\/|$)|[A-Za-z]:[\\/]|\\\\)/;

function validateSaveDirDraft(draft: string, hasCustomSaveDir: boolean): string | null {
  const trimmed = draft.trim();
  if (trimmed === "") {
    return hasCustomSaveDir
      ? "Enter a folder path, or click Reset to Downloads to restore the default folder."
      : null;
  }
  if (trimmed.includes("\0")) {
    return "Save directory path cannot contain null characters.";
  }
  if (!ABSOLUTE_SAVE_DIR_RE.test(trimmed)) {
    return "Enter an absolute folder path (for example /Users/you/Downloads).";
  }
  return null;
}

export function Settings({
  settings,
  allPeers,
  onUpdate,
  onClose,
  updater,
  saveDirError,
}: SettingsProps) {
  const [deviceSearch, setDeviceSearch] = useState("");
  const [saveDirDraft, setSaveDirDraft] = useState(settings.saveDirectory);
  const [saveDirDraftError, setSaveDirDraftError] = useState<string | null>(null);
  const [autoStart, setAutoStart] = useState<AutoStartState>({ status: "loading", enabled: false });
  const [autoStartBusy, setAutoStartBusy] = useState(false);
  const autoStartBusyRef = useRef(false);
  const [browseError, setBrowseError] = useState<string | null>(null);
  const [browseBusy, setBrowseBusy] = useState(false);
  const browseBusyRef = useRef(false);
  const [checkResult, setCheckResult] = useState<UpdateCheckResult | null>(null);
  const [appVersion, setAppVersion] = useState("");
  const toast = useToast();
  const { overlayRef, overlayProps } = useModalWithLabel(onClose, true, "modal-heading");

  useEffect(() => {
    setSaveDirDraft(settings.saveDirectory);
    setSaveDirDraftError(null);
  }, [settings.saveDirectory]);

  useEffect(() => {
    getVersion()
      .then(setAppVersion)
      .catch((e) => {
        logger.warn("Settings", "Could not get app version:", e);
        setAppVersion("?");
      });
  }, []);

  const readAutoStart = useCallback(async () => {
    if (autoStartBusyRef.current) return;
    autoStartBusyRef.current = true;
    setAutoStart((prev) => ({ status: "loading", enabled: prev.enabled }));
    try {
      const enabled = await isEnabled();
      setAutoStart({ status: "ready", enabled });
    } catch (e) {
      setAutoStart((prev) => ({ status: "unavailable", enabled: prev.enabled, error: toErrorMsg(e) }));
    } finally {
      autoStartBusyRef.current = false;
    }
  }, []);

  useEffect(() => {
    void readAutoStart();
  }, [readAutoStart]);

  const toggleAutoStart = async (checked: boolean) => {
    if (autoStartBusyRef.current || autoStart.status === "loading") return;
    autoStartBusyRef.current = true;
    setAutoStartBusy(true);
    try {
      if (checked) {
        await enable();
      } else {
        await disable();
      }
      setAutoStart({ status: "ready", enabled: checked });
    } catch (e) {
      setAutoStart((prev) => ({
        status: "unavailable", enabled: prev.enabled,
        error: toErrorMsg(e), retryEnabled: checked,
      }));
    } finally {
      autoStartBusyRef.current = false;
      setAutoStartBusy(false);
    }
  };

  const devices = allPeers.filter((p) => !p.is_self);
  const filteredDevices = devices.filter((p) => deviceMatches(p, deviceSearch));

  const toggleHidden = (id: string) => {
    const hidden = settings.hiddenNodes.includes(id)
      ? settings.hiddenNodes.filter((h) => h !== id)
      : [...settings.hiddenNodes, id];
    onUpdate({ hiddenNodes: hidden });
  };

  const handleCheckUpdates = async () => {
    setCheckResult(null);
    const result = await updater.check();
    setCheckResult(result);
    if (result.status === "idle") {
      toast.info("You're up to date", "TailDrop is on the latest version.");
    } else if (result.status === "error") {
      toast.error("Couldn't check for updates", result.error);
    }
  };

  const commitSaveDirDraft = () => {
    const trimmed = saveDirDraft.trim();
    const err = validateSaveDirDraft(saveDirDraft, settings.saveDirectory !== "");
    if (err) {
      setSaveDirDraftError(err);
      return;
    }
    setSaveDirDraftError(null);
    if (trimmed !== settings.saveDirectory) {
      setSaveDirDraft(trimmed);
      onUpdate({ saveDirectory: trimmed });
    }
  };

  const handleResetSaveDir = () => {
    setSaveDirDraft("");
    setSaveDirDraftError(null);
    if (settings.saveDirectory !== "") {
      onUpdate({ saveDirectory: "" });
    }
  };

  const handleBrowse = async () => {
    if (browseBusyRef.current) return;
    browseBusyRef.current = true;
    setBrowseBusy(true);
    setBrowseError(null);
    try {
      const selected = await open({ directory: true });
      if (typeof selected === "string") {
        setSaveDirDraft(selected);
        setSaveDirDraftError(null);
        onUpdate({ saveDirectory: selected });
      }
    } catch (e) {
      setBrowseError(toErrorMsg(e));
    } finally {
      browseBusyRef.current = false;
      setBrowseBusy(false);
    }
  };

  const effectiveSaveDirError = saveDirDraftError ?? saveDirError ?? null;

  const updateStatus = updater.status === "idle" ? checkResult?.status ?? "idle" : updater.status;
  const updateError = checkResult?.status === "error" &&
    (!updater.errorStep || updater.errorStep === "check")
    ? checkResult.error ?? updater.error : updater.error;
  const updateMessage = updateStatus === "checking" ? "Checking for updates…"
    : updateStatus === "available" ? `TailDrop ${updater.version ?? "update"} is available.`
    : updateStatus === "downloading" ? updater.progress === undefined ? "Downloading update…" : `Downloading update… ${updater.progress}%`
    : updateStatus === "draining" ? `Waiting for transfers…${updater.activeCount === undefined ? "" : ` ${updater.activeCount} active operations remaining.`}`
    : updateStatus === "applying" ? "Installing update…"
    : updateStatus === "relaunching" ? "Relaunching TailDrop…"
    : updateStatus === "downloaded" ? "Update downloaded. Ready to install."
    : updateStatus === "ready" ? "Update ready. Relaunch to finish installing."
    : updateStatus === "error" ? `${updater.errorStep === "relaunch" ? "Couldn't relaunch TailDrop"
      : updater.errorStep === "apply" ? "Couldn't install update"
      : updater.errorStep === "download" ? "Couldn't download update" : "Couldn't check for updates"}: ${updateError ?? "Please try again."}`
    : checkResult?.status === "idle" ? "You're up to date" : null;
  const handleUpdateAction = () => {
    if (updateStatus === "available" || (updateStatus === "error" && updater.errorStep === "download")) {
      void updater.download();
    } else if (updateStatus === "draining") {
      void updater.cancelDrain();
    } else if (updateStatus === "downloaded" || (updateStatus === "error" && updater.errorStep === "apply")) {
      void updater.apply();
    } else if (updateStatus === "ready" || (updateStatus === "error" && updater.errorStep === "relaunch")) {
      void updater.install();
    } else {
      void handleCheckUpdates();
    }
  };

  return (
    <div className="settings-overlay" ref={overlayRef} {...overlayProps} onClick={onClose}>
      <div className="settings-panel" onClick={(e) => e.stopPropagation()}>
        <div className="settings-header">
          <h2 id="modal-heading">Settings</h2>
          <button
            className="icon-btn icon-btn-close"
            onClick={onClose}
            aria-label="Close settings"
          >
            ✕
          </button>
        </div>

        <div className="settings-body">
          {/* ── Receiving ── */}
          <section className="settings-card" aria-label="Receiving settings">
            <h3 className="settings-card-heading">
              <span className="settings-card-icon" aria-hidden="true">📥</span>
              Receiving
            </h3>

            <div className="settings-field">
              <label className="settings-field-label" htmlFor="save-directory">
                Save directory
              </label>
              <div className="settings-directory-row">
                <input
                  id="save-directory"
                  type="text"
                  className="settings-input"
                  value={saveDirDraft}
                  onChange={(e) => {
                    setSaveDirDraft(e.target.value);
                    if (saveDirDraftError) setSaveDirDraftError(null);
                  }}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      e.preventDefault();
                      commitSaveDirDraft();
                    }
                  }}
                  onBlur={commitSaveDirDraft}
                  placeholder="Downloads folder"
                  spellCheck={false}
                  aria-invalid={effectiveSaveDirError ? true : undefined}
                  aria-describedby={effectiveSaveDirError ? "save-directory-error" : undefined}
                />
                <button
                  type="button"
                  className="btn-secondary btn-browse"
                  onClick={handleBrowse}
                  disabled={browseBusy}
                  aria-describedby={browseError ? "browse-directory-error" : undefined}
                >
                  Browse
                </button>
                {settings.saveDirectory !== "" && (
                  <button
                    type="button"
                    className="btn-secondary btn-reset-save-dir"
                    onClick={handleResetSaveDir}
                  >
                    Reset to Downloads
                  </button>
                )}
              </div>
              {browseError && (
                <p className="settings-field-error" id="browse-directory-error" role="alert">
                  Couldn't open folder picker: {browseError}. Try Browse again.
                </p>
              )}
              {effectiveSaveDirError && (
                <p className="settings-field-error" id="save-directory-error" role="alert">
                  <span className="settings-error-icon" aria-hidden="true">⚠</span>
                  {effectiveSaveDirError}
                </p>
              )}
            </div>

            <ToggleSwitch
              checked={settings.autoAccept}
              onChange={(c) => onUpdate({ autoAccept: c })}
              label="Auto-accept incoming files"
            />
          </section>

          {/* ── Application ── */}
          <section className="settings-card" aria-label="Application settings">
            <h3 className="settings-card-heading">
              <span className="settings-card-icon" aria-hidden="true">⚙</span>
              Application
            </h3>

            <ToggleSwitch
              checked={settings.notifications ?? false}
              onChange={(c) => onUpdate({ notifications: c })}
              label="Desktop notifications"
            />
            <ToggleSwitch
              checked={autoStart.enabled}
              onChange={toggleAutoStart}
              disabled={autoStart.status !== "ready" || autoStartBusy}
              label="Start on boot"
            />
            {(autoStart.status === "loading" || autoStartBusy) && (
              <p className="settings-hint" role="status">
                {autoStartBusy ? "Saving start-on-boot setting…" : "Loading start-on-boot setting…"}
              </p>
            )}
            {autoStart.status === "unavailable" && !autoStartBusy && (
              <div className="settings-native-error">
                <p className="settings-field-error" role="alert">
                  Start on boot is unavailable: {autoStart.error}
                </p>
                <button className="btn-secondary" onClick={() => {
                  if (autoStart.retryEnabled === undefined) void readAutoStart();
                  else void toggleAutoStart(autoStart.retryEnabled);
                }} aria-label="Retry start on boot">
                  Retry
                </button>
              </div>
            )}
          </section>

          {/* ── Device visibility ── */}
          <section className="settings-card" aria-label="Device visibility settings">
            <h3 className="settings-card-heading">
              <span className="settings-card-icon" aria-hidden="true">👁</span>
              Device visibility
            </h3>

            <ToggleSwitch
              checked={settings.showOfflineNodes ?? false}
              onChange={(c) => onUpdate({ showOfflineNodes: c })}
              label="Show offline nodes"
            />
            <ToggleSwitch
              checked={settings.showExitNodes ?? false}
              onChange={(c) => onUpdate({ showExitNodes: c })}
              label="Show Mullvad / exit nodes"
            />

            <p className="settings-hint">
              Toggled devices appear in the sidebar, subject to the filters above.
            </p>

            <div className="settings-field">
              <label className="settings-field-label" htmlFor="device-search">
                Search devices
              </label>
              <div className="settings-search-row">
                <input
                  id="device-search"
                  type="text"
                  className="settings-input"
                  value={deviceSearch}
                  onChange={(e) => setDeviceSearch(e.target.value)}
                  placeholder="Search devices…"
                />
                {deviceSearch && (
                  <button
                    className="settings-search-clear"
                    onClick={() => setDeviceSearch("")}
                    aria-label="Clear search"
                  >
                    ✕
                  </button>
                )}
              </div>
            </div>

            {devices.length === 0 ? (
              <p className="settings-empty">No devices discovered yet</p>
            ) : filteredDevices.length === 0 ? (
              <p className="settings-empty">No matching devices</p>
            ) : (
              <div className="settings-device-list">
                {filteredDevices.map((device) => {
                  const visible = !settings.hiddenNodes.includes(device.id);
                  return (
                    <div
                      key={`${device.public_key}:${device.id}`}
                      className="settings-device-row"
                      title={device.display_name}
                    >
                      <span className={`settings-device-dot ${device.online ? "online" : ""}`} />
                      <span className="settings-device-os">{getOsIcon(device.os)}</span>
                      <span className="settings-device-name">{device.display_name}</span>
                      <span className="settings-device-visible">Visible</span>
                      <ToggleSwitch
                        checked={visible}
                        onChange={() => toggleHidden(device.id)}
                        label={`${device.display_name} visibility`}
                        compact
                      />
                    </div>
                  );
                })}
              </div>
            )}
          </section>
        </div>

        <div className="settings-footer">
          {updateMessage && (
            <div className="settings-update-status" role={updateStatus === "error" ? "alert" : "status"}>
              <p className={updateStatus === "error" ? "settings-field-error" : undefined}>{updateMessage}</p>
              {updateStatus === "downloading" && (
                <progress max={100} value={updater.progress} aria-label="Update download progress" />
              )}
            </div>
          )}
          <div className="settings-footer-left">
            <span className="settings-version">
              {appVersion ? `TailDrop v${appVersion}` : "TailDrop"}
            </span>
            <span className="settings-dot-sep" aria-hidden="true">·</span>
          </div>
          <button
            className="btn-update"
            onClick={handleUpdateAction}
            disabled={
              updateStatus === "checking" || updateStatus === "downloading" || updateStatus === "applying" || updateStatus === "relaunching"
            }
          >
            {updateStatus === "checking"
              ? "Checking…"
              : updateStatus === "downloading"
                ? "Downloading…"
                : updateStatus === "draining" ? "Cancel update"
                  : updateStatus === "applying" ? "Installing…"
                  : updateStatus === "relaunching" ? "Relaunching…"
                  : updateStatus === "downloaded" ? "Install update"
                  : updateStatus === "available" ? "Download & Install"
                  : updateStatus === "ready" ? "Relaunch now"
                    : updateStatus === "error" ? "Retry" : "Check for updates"}
          </button>
        </div>
      </div>
    </div>
  );
}
