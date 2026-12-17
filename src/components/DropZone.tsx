import { useState, useEffect, useCallback, useRef } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import type { Peer } from "../types";
import { useToast } from "./ToastProvider";
import { useModalWithLabel } from "../hooks/useModal";
import { logger } from "../lib/logger";
import { toErrorMsg } from "../lib/toErrorMsg";

interface DropZoneProps {
  selectedPeer: Peer | null;
  onSendFiles: (peer: Peer, filePaths: string[]) => void;
  peers: Peer[];
}

// Bug #2: Uses Tauri native drag-drop (file paths) instead of HTML5 DnD (File blobs)
// This avoids the massive JSON serialization of file data over IPC.
export function DropZone({ selectedPeer, onSendFiles, peers }: DropZoneProps) {
  const [isDragging, setIsDragging] = useState(false);
  const [pendingPaths, setPendingPaths] = useState<string[]>([]);
  const [showPeerPicker, setShowPeerPicker] = useState(false);
  const [dragUnavailable, setDragUnavailable] = useState(false);
  const dropzoneRef = useRef<HTMLDivElement>(null);
  const processRef = useRef<((paths: string[]) => void) | undefined>(undefined);
  const mountedRef = useRef(true);
  const browseBusyRef = useRef(false);
  const toast = useToast();
  // Keep the latest toast in a ref so the event listener (registered once on
  // mount) always calls the current one without re-registering.
  const toastRef = useRef(toast);
  useEffect(() => {
    toastRef.current = toast;
  }, [toast]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const processFiles = useCallback(
    (paths: string[]) => {
      if (selectedPeer && selectedPeer.online) {
        onSendFiles(selectedPeer, paths);
      } else {
        // Accumulate if the picker is already open — don't silently
        // replace the previous drop's files.
        setPendingPaths((prev) =>
          showPeerPicker ? [...prev, ...paths] : paths,
        );
        setShowPeerPicker(true);
      }
    },
    [selectedPeer, onSendFiles, showPeerPicker]
  );

  // Keep ref in sync for the Tauri event listener (effect, not render-phase
  // write — StrictMode/concurrent safe).
  useEffect(() => {
    processRef.current = processFiles;
  }, [processFiles]);

  // Peer picker modal: useModal handles Escape + focus, onClose clears state.
  const closePeerPicker = useCallback(() => {
    setShowPeerPicker(false);
    setPendingPaths([]);
  }, []);
  const { overlayRef: pickerRef, overlayProps: pickerProps } = useModalWithLabel(
    closePeerPicker,
    showPeerPicker,
    "peer-picker-heading",
  );

  // Tauri native drag-and-drop — gives file paths directly
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const hitTest = (position: { x: number; y: number }) => {
      const zone = dropzoneRef.current;
      if (disposed || !zone?.isConnected || zone.closest('[inert], [hidden]')) return false;
      // Native drag positions are physical pixels; DOM rectangles use CSS pixels.
      const scale = window.devicePixelRatio || 1;
      const x = position.x / scale;
      const y = position.y / scale;
      for (let el: HTMLElement | null = zone; el; el = el.parentElement) {
        const style = getComputedStyle(el);
        if (style.display === "none" || style.visibility === "hidden" ||
          style.visibility === "collapse" || style.opacity === "0") return false;
      }
      if (Array.from(document.querySelectorAll<HTMLElement>('[aria-modal="true"]')).some((modal) =>
        !modal.closest('[hidden], [inert]') && getComputedStyle(modal).display !== "none" && getComputedStyle(modal).visibility !== "hidden",
      )) return false;
      const rect = zone.getBoundingClientRect();
      return rect.width > 0 && rect.height > 0 &&
        x >= 0 && y >= 0 && x < window.innerWidth && y < window.innerHeight &&
        x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom;
    };
    const register = async () => {
      try {
        const stop = await getCurrentWebview().onDragDropEvent((event) => {
          if (disposed) return;
          // Log state transitions only; 'over' fires ~30×/sec while hovering.
          if (event.payload.type !== "over") {
            logger.debug("DropZone", "drag event =", event.payload.type);
          }
          if (event.payload.type === "enter" || event.payload.type === "over") {
            setIsDragging(hitTest(event.payload.position));
          } else if (event.payload.type === "leave") {
            setIsDragging(false);
          } else if (event.payload.type === "drop") {
            setIsDragging(false);
            if (!hitTest(event.payload.position)) return;
            const paths = event.payload.paths;
            if (paths && paths.length > 0) {
              processRef.current?.(paths);
            } else {
              // Empty drop — no sendable paths (e.g. a file from Recycle Bin).
              logger.debug("DropZone", "empty drop → calling toast.error");
              toastRef.current.error(
                "No files to send",
                "Drop files from Finder/Explorer, not the Recycle Bin.",
              );
            }
          }
        });
        if (disposed) stop();
        else unlisten = stop;
      } catch (e) {
        logger.warn("DropZone", "drag registration failed:", toErrorMsg(e));
        if (!disposed) setDragUnavailable(true);
      }
    };
    void register();
    return () => {
      disposed = true;
      try { unlisten?.(); } catch (e) {
        logger.debug("DropZone", "drag cleanup failed:", toErrorMsg(e));
      }
    };
  }, []);

  // File picker using Tauri dialog plugin — returns file paths
  const handleBrowse = useCallback(async () => {
    if (browseBusyRef.current) return;
    browseBusyRef.current = true;
    try {
      const selected = await open({ multiple: true });
      if (!mountedRef.current) return;
      if (selected) {
        const paths = Array.isArray(selected) ? selected : [selected];
        if (paths.length > 0) {
          processRef.current?.(paths);
        }
      }
    } catch (e) {
      if (!mountedRef.current) return;
      const msg = toErrorMsg(e);
      logger.warn("DropZone", "file picker failed:", msg);
      toastRef.current.error("Couldn't open file picker", msg);
    } finally {
      browseBusyRef.current = false;
    }
  }, []);

  const handlePeerSelect = useCallback(
    (peer: Peer) => {
      onSendFiles(peer, pendingPaths);
      setPendingPaths([]);
      setShowPeerPicker(false);
    },
    [pendingPaths, onSendFiles]
  );

  const onlinePeers = peers.filter((p) => p.online);

  return (
    <div className="dropzone-container">
      <div
        ref={dropzoneRef}
        className={`dropzone ${isDragging ? "dragging" : ""} ${selectedPeer ? "has-target" : ""}`}
        role="button"
        tabIndex={0}
        aria-label="Drop files here to send via Taildrop, or press Enter to browse"
        onClick={() => {
          void handleBrowse();
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            void handleBrowse();
          }
        }}
      >
        <div className="dropzone-content">
          {isDragging ? (
            <>
              <div className="dropzone-icon">📥</div>
              <div className="dropzone-text">Drop files here</div>
            </>
          ) : selectedPeer ? (
            <>
              <div className="dropzone-icon">{selectedPeer.online ? "📤" : "⚠️"}</div>
              <div className="dropzone-text">
                {selectedPeer.online ? (
                  <>Drop files to send to <strong>{selectedPeer.display_name}</strong></>
                ) : (
                  <><strong>{selectedPeer.display_name}</strong> is offline</>
                )}
              </div>
              <div className="dropzone-hint">
                {selectedPeer.online ? "or click to browse" : "select an online node to send files"}
              </div>
            </>
          ) : (
            <>
              <div className="dropzone-icon">📁</div>
              <div className="dropzone-text">
                Drop files here to send via Taildrop
              </div>
              <div className="dropzone-hint">
                Select a node first, or drop to choose
              </div>
            </>
          )}
        </div>
      </div>
      {dragUnavailable && (
        <p className="dropzone-hint" role="status">
          Drag and drop is unavailable.{" "}
          <button type="button" className="btn-link" onClick={() => { void handleBrowse(); }}>Browse files</button>
        </p>
      )}

      {showPeerPicker && pendingPaths.length > 0 && (
        <div className="peer-picker-overlay" ref={pickerRef} {...pickerProps} onClick={closePeerPicker}>
          <div className="peer-picker" onClick={(e) => e.stopPropagation()}>
            <h3 id="peer-picker-heading">Send {pendingPaths.length} file(s) to:</h3>
            <div className="peer-picker-list">
              {onlinePeers.map((peer) => (
                <button
                  key={peer.id}
                  className="peer-picker-item"
                  onClick={() => handlePeerSelect(peer)}
                >
                  <span className="status-dot online" />
                  {peer.display_name}
                  <span className="peer-picker-os">{peer.os}</span>
                </button>
              ))}
              {onlinePeers.length === 0 && (
                <div className="empty-state">No online nodes available</div>
              )}
            </div>
            <button
              className="btn-secondary"
              onClick={() => {
                setShowPeerPicker(false);
                setPendingPaths([]);
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
