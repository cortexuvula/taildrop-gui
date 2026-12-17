// @vitest-environment jsdom
import { useRef, useState } from "react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, act, cleanup } from "@testing-library/react";

type DragPayload =
  | { type: "enter" | "over"; position: { x: number; y: number } }
  | { type: "leave" }
  | { type: "drop"; position: { x: number; y: number }; paths: string[] };

let dragHandler: ((event: { payload: DragPayload }) => void) | null = null;
const mockOnDragDropEvent = vi.fn();
const mockOpen = vi.fn();
const mockInvoke = vi.fn();
const eventListeners = new Map<string, (event: { payload: unknown }) => void>();

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: (cb: (event: { payload: DragPayload }) => void) => {
      dragHandler = cb;
      return mockOnDragDropEvent(cb);
    },
  }),
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: (...args: unknown[]) => mockOpen(...args),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((name: string, cb: (event: { payload: unknown }) => void) => {
    eventListeners.set(name, cb);
    return Promise.resolve(() => {
      eventListeners.delete(name);
    });
  }),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onFocusChanged: () => Promise.resolve(() => {}),
  }),
}));

import { DropZone } from "../DropZone";
import { ToastProvider } from "../ToastProvider";
import { TransferHistory } from "../TransferHistory";
import { StagingRecovery } from "../StagingRecovery";
import { useReceipts } from "../../hooks/useReceipts";
import type { AppSettings, Peer, TransferReceipt, TransferRecord } from "../../types";

const peer: Peer = {
  id: "p1",
  public_key: "pk",
  hostname: "alpha",
  dns_name: "alpha.ts.net.",
  display_name: "Alpha",
  machine_name: "alpha",
  os: "macos",
  ips: ["100.64.0.1"],
  online: true,
  is_self: false,
  is_exit_node: false,
};

const baseSettings: AppSettings = {
  hiddenNodes: [],
  saveDirectory: "/downloads",
  autoAccept: false,
  showOfflineNodes: true,
  showExitNodes: true,
  notifications: true,
};

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  dragHandler = null;
  eventListeners.clear();
  mockOnDragDropEvent.mockReset();
  mockOpen.mockReset();
  mockInvoke.mockReset();
  Object.defineProperty(window, "devicePixelRatio", { value: 2, configurable: true });
  Object.defineProperty(window, "innerWidth", { value: 800, configurable: true });
  Object.defineProperty(window, "innerHeight", { value: 600, configurable: true });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("DropZone hit-testing, modal inertness, and registration fallback (#4, #25)", () => {
  it("hit-tests Retina physical coordinates against .dropzone and ignores outside or modal-blocked drops", async () => {
    mockOnDragDropEvent.mockResolvedValue(() => {});
    const onSendFiles = vi.fn();

    const { container } = render(
      <ToastProvider>
        <DropZone selectedPeer={peer} onSendFiles={onSendFiles} peers={[peer]} />
      </ToastProvider>,
    );

    const zone = container.querySelector(".dropzone") as HTMLElement;
    vi.spyOn(zone, "getBoundingClientRect").mockReturnValue({
      left: 100,
      top: 100,
      right: 400,
      bottom: 300,
      width: 300,
      height: 200,
      x: 100,
      y: 100,
      toJSON: () => {},
    });

    await waitFor(() => expect(dragHandler).not.toBeNull());

    // Outside CSS rect (physical 900, 700 -> CSS 450, 350): ignored.
    act(() => {
      dragHandler!({
        payload: { type: "drop", position: { x: 900, y: 700 }, paths: ["/tmp/outside.txt"] },
      });
    });
    expect(onSendFiles).not.toHaveBeenCalled();

    // Inside CSS rect (physical 400, 300 -> CSS 200, 150): dispatches.
    act(() => {
      dragHandler!({
        payload: { type: "drop", position: { x: 400, y: 300 }, paths: ["/tmp/inside.txt"] },
      });
    });
    expect(onSendFiles).toHaveBeenCalledTimes(1);
    expect(onSendFiles).toHaveBeenCalledWith(peer, ["/tmp/inside.txt"]);

    // While an aria-modal dialog is open, in-rect drops are ignored.
    const modal = document.createElement("div");
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");
    document.body.appendChild(modal);
    try {
      act(() => {
        dragHandler!({
          payload: { type: "drop", position: { x: 400, y: 300 }, paths: ["/tmp/blocked.txt"] },
        });
      });
      expect(onSendFiles).toHaveBeenCalledTimes(1);
    } finally {
      modal.remove();
    }
  });

  it("shows Browse fallback when drag registration fails and disposes late listeners on unmount", async () => {
    mockOnDragDropEvent.mockRejectedValueOnce(new Error("webview drag unavailable"));
    mockOpen.mockResolvedValueOnce(["/tmp/browsed.txt"]);
    const onSendFiles = vi.fn();

    const { unmount } = render(
      <ToastProvider>
        <DropZone selectedPeer={peer} onSendFiles={onSendFiles} peers={[peer]} />
      </ToastProvider>,
    );

    const status = await screen.findByRole("status");
    expect(status.textContent).toContain("Drag and drop is unavailable");
    fireEvent.click(screen.getByRole("button", { name: "Browse files" }));
    await waitFor(() => {
      expect(onSendFiles).toHaveBeenCalledWith(peer, ["/tmp/browsed.txt"]);
    });
    unmount();

    // Late resolution after unmount must call the returned unlisten cleanup.
    const late = deferred<() => void>();
    const stopSpy = vi.fn();
    mockOnDragDropEvent.mockReturnValueOnce(late.promise);
    const second = render(
      <ToastProvider>
        <DropZone selectedPeer={peer} onSendFiles={onSendFiles} peers={[peer]} />
      </ToastProvider>,
    );
    second.unmount();
    await act(async () => {
      late.resolve(stopSpy);
      await late.promise;
    });
    expect(stopSpy).toHaveBeenCalledTimes(1);
  });
});

describe("TransferHistory reconciliation, guarded async actions, staging sync, and full names (#5, #19, #20, #29)", () => {
  it("reconciles receive records by receiveId without merging unrelated same-filename receives", () => {
    const transfers: TransferRecord[] = [
      {
        id: "r-1",
        receiveId: "recv-1",
        filename: "report.pdf",
        peerName: "Alpha",
        direction: "received",
        timestamp: 200,
        status: "success",
        savedPath: "/downloads/report.pdf",
      },
      {
        id: "r-2",
        receiveId: "recv-2",
        filename: "report.pdf",
        peerName: "Alpha",
        direction: "received",
        timestamp: 300,
        status: "error",
        error: "frontend-only failure",
      },
    ];
    const receipts: TransferReceipt[] = [
      {
        seq: 1,
        id: "rcpt-1",
        receiveId: "recv-1",
        filename: "report.pdf",
        savedName: "report.pdf",
        savedPath: "/downloads/report.pdf",
        size: 1024,
        peerName: "Alpha",
        direction: "received",
        status: "saved",
        timestamp: 210,
      },
    ];

    render(
      <TransferHistory
        transfers={transfers}
        incomingFiles={[
          { name: "very-long-incoming-filename-that-should-wrap-cleanly-before-accept.tar.gz", size: 42 },
        ]}
        receipts={receipts}
        onAcceptFile={vi.fn()}
        onShowInFolder={vi.fn()}
      />,
    );

    // Exactly one Saved receipt row + one distinct frontend-only error row (not merged by filename).
    expect(screen.getAllByText("report.pdf")).toHaveLength(2);
    expect(screen.getByText("frontend-only failure")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Show report.pdf in folder" })).toBeTruthy();

    // Incoming name wraps visibly and Accept button carries complete filename.
    const incomingName = screen.getByText(
      "very-long-incoming-filename-that-should-wrap-cleanly-before-accept.tar.gz",
    );
    expect(incomingName.style.whiteSpace).toBe("normal");
    expect(incomingName.style.overflowWrap).toBe("anywhere");
    expect(
      screen.getByRole("button", {
        name: "Accept very-long-incoming-filename-that-should-wrap-cleanly-before-accept.tar.gz",
      }),
    ).toBeTruthy();
  });

  it("guards async Show in folder / Retry actions against duplicate clicks, surfaces rejection errors, and syncs staging action visibility", async () => {
    const showDef = deferred<void>();
    const onShowInFolder = vi.fn(() => showDef.promise);
    const onRetryInbox = vi.fn().mockRejectedValue(new Error("inbox offline"));
    const onRecoverStaging = vi.fn();

    const receipts: TransferReceipt[] = [
      {
        seq: 1,
        id: "rcpt-saved",
        filename: "a.txt",
        savedName: "a.txt",
        savedPath: "/downloads/a.txt",
        size: 10,
        peerName: "Alpha",
        direction: "received",
        status: "saved",
        timestamp: 100,
      },
      {
        seq: 2,
        id: "rcpt-inbox",
        filename: "b.txt",
        savedName: "",
        savedPath: "",
        size: 0,
        peerName: "Alpha",
        direction: "received",
        status: "failed",
        error: "timeout",
        timestamp: 110,
        recovery: { kind: "inbox" },
        landingId: "lid-b",
      },
      {
        seq: 3,
        id: "rcpt-staging",
        filename: "c.txt",
        savedName: "",
        savedPath: "",
        size: 0,
        peerName: "Alpha",
        direction: "received",
        status: "failed",
        error: "partial",
        timestamp: 120,
        recovery: { kind: "staging", stagingPath: "/tmp/taildrop-accept-1" },
      },
    ];

    const { rerender } = render(
      <TransferHistory
        transfers={[]}
        incomingFiles={[{ name: "b.txt", size: 10, landingId: "lid-b" }]}
        receipts={receipts}
        onAcceptFile={vi.fn()}
        onShowInFolder={onShowInFolder}
        onRetryInbox={onRetryInbox}
        onRecoverStaging={onRecoverStaging}
        stagingDirs={[{ path: "/tmp/taildrop-accept-1", files: [{ name: "c.txt", size: 5 }] }]}
        stagingOps={{ "/tmp/taildrop-accept-1": "recovering" }}
        stagingOpErrors={{ "/tmp/taildrop-accept-1": "disk full" }}
      />,
    );

    const showBtn = screen.getByRole("button", { name: "Show a.txt in folder" }) as HTMLButtonElement;
    fireEvent.click(showBtn);
    fireEvent.click(showBtn);
    expect(onShowInFolder).toHaveBeenCalledTimes(1);
    expect(showBtn.disabled).toBe(true);

    await act(async () => {
      showDef.reject(new Error("xdg-open exited 3"));
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText("xdg-open exited 3")).toBeTruthy();
      expect(showBtn.disabled).toBe(false);
    });

    fireEvent.click(screen.getByRole("button", { name: "Retry b.txt" }));
    expect(onRetryInbox).toHaveBeenCalledWith({
      receiptId: "rcpt-inbox",
      filename: "b.txt",
      landingId: "lid-b",
    });
    await waitFor(() => {
      expect(screen.getByText("inbox offline")).toBeTruthy();
    });

    const recoverBtn = screen.getByRole("button", {
      name: "Recover c.txt from staging",
    }) as HTMLButtonElement;
    expect(recoverBtn.disabled).toBe(true);
    expect(recoverBtn.textContent).toBe("Recovering…");
    expect(screen.getByText("disk full")).toBeTruthy();

    // Once the staging dir is resolved and removed from stagingDirs, the stale Recover button disappears.
    rerender(
      <TransferHistory
        transfers={[]}
        incomingFiles={[]}
        receipts={receipts}
        onAcceptFile={vi.fn()}
        onShowInFolder={onShowInFolder}
        onRetryInbox={onRetryInbox}
        onRecoverStaging={onRecoverStaging}
        stagingDirs={[]}
        stagingOps={{}}
        stagingOpErrors={{}}
      />,
    );
    expect(screen.queryByRole("button", { name: "Recover c.txt from staging" })).toBeNull();
  });
});

describe("useReceipts versioned reconciliation and modal focus fallback (#21, #22, #47)", () => {
  function ReceiptsHarness() {
    const r = useReceipts({ settings: baseSettings });
    return (
      <div>
        <div data-testid="groups">{JSON.stringify(r.stagingDirs?.dirs ?? [])}</div>
        <div data-testid="errors">{JSON.stringify(r.stagingOpErrors)}</div>
        <div data-testid="receipts">{JSON.stringify(r.receipts.map((x) => x.savedName))}</div>
        <button onClick={() => { void r.recoverStaging("/tmp/taildrop-accept-a"); }}>
          RecoverA
        </button>
        <button onClick={() => { void r.discardStaging("/tmp/taildrop-accept-a"); }}>
          DiscardA
        </button>
      </div>
    );
  }

  it("reconciles remaining files after both failed and succeeded recovery and blocks delayed scan resurrection", async () => {
    const delayedMountScan = deferred<{ dirs: Array<{ path: string; files: Array<{ name: string; size: number }> }> }>();
    let scanCalls = 0;
    let receiptCalls = 0;

    mockInvoke.mockImplementation((cmd: string) => {
      if (cmd === "get_recent_receipts") {
        receiptCalls += 1;
        if (receiptCalls >= 2) {
          return Promise.resolve({
            receipts: [
              {
                seq: 1,
                id: "salvaged-1",
                filename: "ok.bin",
                savedName: "ok.bin",
                savedPath: "/downloads/ok.bin",
                size: 10,
                peerName: null,
                direction: "received",
                status: "salvaged",
                timestamp: 100,
              },
            ],
            nextSinceSeq: 1,
            hasMore: false,
            reset: false,
          });
        }
        return Promise.resolve({ receipts: [], nextSinceSeq: 0, hasMore: false, reset: false });
      }
      if (cmd === "staging_recovery_scan") {
        scanCalls += 1;
        if (scanCalls === 1) return delayedMountScan.promise;
        // After partial failure: ok.bin moved, bad.bin still remains.
        if (scanCalls === 2) {
          return Promise.resolve({
            dirs: [{ path: "/tmp/taildrop-accept-a", files: [{ name: "bad.bin", size: 5 }] }],
          });
        }
        // After "successful" recovery that still left a file behind (#47): group remains!
        if (scanCalls === 3) {
          return Promise.resolve({
            dirs: [{ path: "/tmp/taildrop-accept-a", files: [{ name: "locked.bin", size: 5 }] }],
          });
        }
        // After discard: empty.
        return Promise.resolve({ dirs: [] });
      }
      if (cmd === "recover_staging_files") {
        // First recover fails partway; second resolves Ok while file remains.
        if (scanCalls < 2) return Promise.reject(new Error("permission denied on bad.bin"));
        return Promise.resolve([]);
      }
      if (cmd === "discard_staging_dir") {
        return Promise.resolve();
      }
      return Promise.resolve();
    });

    render(<ReceiptsHarness />);

    // Seed initial group via startup event while mount scan is still pending.
    await waitFor(() => expect(eventListeners.has("staging-recovery-found")).toBe(true));
    act(() => {
      eventListeners.get("staging-recovery-found")!({
        payload: {
          dirs: [
            {
              path: "/tmp/taildrop-accept-a",
              files: [
                { name: "ok.bin", size: 10 },
                { name: "bad.bin", size: 5 },
              ],
            },
          ],
        },
      });
    });
    expect(screen.getByTestId("groups").textContent).toContain("ok.bin");

    // 1. Partial failure updates remaining files to [bad.bin], replays salvaged ok.bin, and keeps error.
    fireEvent.click(screen.getByRole("button", { name: "RecoverA" }));
    await waitFor(() => {
      expect(screen.getByTestId("errors").textContent).toContain("permission denied on bad.bin");
      expect(screen.getByTestId("groups").textContent).toContain("bad.bin");
      expect(screen.getByTestId("groups").textContent).not.toContain("ok.bin");
      expect(screen.getByTestId("receipts").textContent).toContain("ok.bin");
    });

    // 2. Even when recover_staging_files resolves Ok, group stays if scan still reports remaining files (#47).
    fireEvent.click(screen.getByRole("button", { name: "RecoverA" }));
    await waitFor(() => {
      expect(screen.getByTestId("groups").textContent).toContain("locked.bin");
    });

    // 3. Discard removes the group, and resolving the old pre-recovery mount scan CANNOT resurrect it.
    fireEvent.click(screen.getByRole("button", { name: "DiscardA" }));
    await waitFor(() => {
      expect(screen.getByTestId("groups").textContent).toBe("[]");
    });

    await act(async () => {
      delayedMountScan.resolve({
        dirs: [{ path: "/tmp/taildrop-accept-a", files: [{ name: "stale.bin", size: 1 }] }],
      });
      await delayedMountScan.promise;
    });
    expect(screen.getByTestId("groups").textContent).toBe("[]");

    // Late unversioned staging-recovery-found event for operated path cannot resurrect it either.
    act(() => {
      eventListeners.get("staging-recovery-found")!({
        payload: {
          dirs: [{ path: "/tmp/taildrop-accept-a", files: [{ name: "stale.bin", size: 1 }] }],
        },
      });
    });
    expect(screen.getByTestId("groups").textContent).toBe("[]");
  });

  it("restores focus to fallback when the Review trigger unmounts after resolving the last group (#22)", async () => {
    function FocusFallbackHarness() {
      const sendTabRef = useRef<HTMLButtonElement>(null);
      const [hasGroup, setHasGroup] = useState(true);
      const [open, setOpen] = useState(false);

      return (
        <div>
          <button ref={sendTabRef}>Send</button>
          {hasGroup && (
            <button onClick={() => setOpen(true)}>Review</button>
          )}
          {open && (
            <StagingRecovery
              dirs={hasGroup ? [{ path: "/tmp/taildrop-accept-1", files: [{ name: "a.bin", size: 1 }] }] : []}
              busy={{}}
              errors={{}}
              onRecover={() => {
                setHasGroup(false);
                return Promise.resolve();
              }}
              onDiscard={() => Promise.resolve()}
              onClearError={() => {}}
              onClose={() => setOpen(false)}
              restoreFocusFallbackRef={sendTabRef}
            />
          )}
        </div>
      );
    }

    render(<FocusFallbackHarness />);
    const reviewBtn = screen.getByRole("button", { name: "Review" });
    reviewBtn.focus();
    fireEvent.click(reviewBtn);

    // Resolve the last group — Review button unmounts while dialog stays open showing Done.
    fireEvent.click(screen.getByRole("button", { name: /Recover 1 file/i }));
    await waitFor(() => {
      expect(screen.queryByRole("button", { name: "Review" })).toBeNull();
    });

    // Close dialog via Done — focus falls back cleanly to Send tab instead of document.body.
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => {
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Send" }));
    });
  });

  it("clears stale confirmingDiscard after group removal so the very next Escape closes the dialog (#65)", async () => {
    const onClose = vi.fn();

    function DiscardEscapeHarness() {
      const [dirs, setDirs] = useState([
        { path: "/tmp/taildrop-accept-1", files: [{ name: "a.bin", size: 10 }] },
        { path: "/tmp/taildrop-accept-2", files: [{ name: "b.bin", size: 20 }] },
      ]);
      return (
        <StagingRecovery
          dirs={dirs}
          busy={{}}
          errors={{}}
          onRecover={() => Promise.resolve()}
          onDiscard={(path) => {
            setDirs((prev) => prev.filter((d) => d.path !== path));
            return Promise.resolve();
          }}
          onClearError={() => {}}
          onClose={onClose}
        />
      );
    }

    render(<DiscardEscapeHarness />);

    // Open discard confirmation for group 1 and confirm discard so group 1 leaves `dirs`.
    fireEvent.click(screen.getAllByRole("button", { name: "Discard…" })[0]);
    const confirmBtn = await screen.findByRole("button", { name: "Discard 1 file" });
    fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(screen.queryByText("/tmp/taildrop-accept-1")).toBeNull();
    });

    // The very first Escape must close the dialog rather than being swallowed by stale confirmingDiscard.
    fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("does not cancel discard confirmation on Escape while discarding is in flight (closes dialog instead) (#65)", async () => {
    const onClose = vi.fn();

    function InFlightDiscardHarness() {
      const [busy, setBusy] = useState<Record<string, "recovering" | "discarding">>({});
      return (
        <StagingRecovery
          dirs={[{ path: "/tmp/taildrop-accept-1", files: [{ name: "a.bin", size: 10 }] }]}
          busy={busy}
          errors={{}}
          onRecover={() => Promise.resolve()}
          onDiscard={(path) => {
            setBusy({ [path]: "discarding" });
            return new Promise<void>(() => {});
          }}
          onClearError={() => {}}
          onClose={onClose}
        />
      );
    }

    render(<InFlightDiscardHarness />);

    fireEvent.click(screen.getByRole("button", { name: "Discard…" }));
    fireEvent.click(await screen.findByRole("button", { name: "Discard 1 file" }));

    const cancelBtn = screen.getByRole("button", { name: "Cancel" }) as HTMLButtonElement;
    expect(cancelBtn.disabled).toBe(true);

    // Pressing Escape mid-discard must NOT dismiss the locked confirmation (bypassing disabled Cancel);
    // it falls through to useModal to close the dialog cleanly.
    fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "Cancel" })).toBeTruthy();
  });
});
