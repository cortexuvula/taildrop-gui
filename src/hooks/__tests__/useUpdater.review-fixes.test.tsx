// @vitest-environment jsdom
//
// Planned integration tests for U2 (update-pipeline-fixes):
// Covers findings #3 (frontend two-phase drain + post-drain persistence),
// #9, #10, #11, #12, #13, #14.
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, renderHook, act, fireEvent, screen, waitFor, cleanup } from "@testing-library/react";
import {
  useUpdater,
  CHECK_TIMEOUT_MS,
  DOWNLOAD_TIMEOUT_MS,
  type UseUpdaterApi,
} from "../useUpdater";
import { useTransfers } from "../useTransfers";
import { useIncomingFiles } from "../useIncomingFiles";
import { useReceipts } from "../useReceipts";
import { DEFAULT_SETTINGS } from "../useSettings";
import { Settings } from "../../components/Settings";
import { ToastProvider } from "../../components/ToastProvider";
import App from "../../App";
import type { Peer } from "../../types";

const mockCheckUpdate = vi.hoisted(() => vi.fn());
const mockRelaunch = vi.hoisted(() => vi.fn());
const mockInvoke = vi.hoisted(() => vi.fn());
const mockListeners = vi.hoisted(
  () => ({}) as Record<string, Array<(e: { payload: unknown }) => void>>,
);

vi.mock("@tauri-apps/plugin-updater", () => ({
  check: (...args: unknown[]) => mockCheckUpdate(...args),
}));

vi.mock("@tauri-apps/plugin-process", () => ({
  relaunch: (...args: unknown[]) => mockRelaunch(...args),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
    mockListeners[event] ??= [];
    mockListeners[event].push(handler);
    return () => {
      mockListeners[event] = (mockListeners[event] ?? []).filter((h) => h !== handler);
    };
  },
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onFocusChanged: async () => () => {},
  }),
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: async () => () => {},
  }),
}));

vi.mock("@tauri-apps/api/app", () => ({
  getVersion: async () => "0.18.2",
}));

vi.mock("@tauri-apps/plugin-autostart", () => ({
  isEnabled: async () => false,
  enable: async () => {},
  disable: async () => {},
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: async () => null,
}));

vi.mock("@tauri-apps/plugin-notification", () => ({
  isPermissionGranted: async () => false,
  requestPermission: async () => "denied",
  sendNotification: vi.fn(),
}));

interface MockUpdateHandle {
  version: string;
  date?: string;
  body?: string;
  download: ReturnType<typeof vi.fn>;
  install: ReturnType<typeof vi.fn>;
  close: ReturnType<typeof vi.fn>;
}

function makeUpdate(overrides: Partial<MockUpdateHandle> = {}): MockUpdateHandle {
  return {
    version: "0.19.0",
    date: "2026-12-16T00:00:00Z",
    body: "Release notes",
    download: vi.fn().mockResolvedValue(undefined),
    install: vi.fn().mockResolvedValue(undefined),
    close: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makePeer(): Peer {
  return {
    id: "p1",
    public_key: "pk1",
    hostname: "studio",
    dns_name: "studio.tailnet.ts.net",
    display_name: "Studio Mac",
    machine_name: "studio",
    os: "macos",
    ips: ["100.64.0.1"],
    online: true,
    is_self: false,
    is_exit_node: false,
  };
}

let storageMap: Record<string, string> = {};

beforeEach(() => {
  mockCheckUpdate.mockReset();
  mockRelaunch.mockReset();
  mockInvoke.mockReset();
  for (const k of Object.keys(mockListeners)) delete mockListeners[k];
  storageMap = {};
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => storageMap[key] ?? null,
    setItem: (key: string, value: string) => {
      storageMap[key] = value;
    },
    removeItem: (key: string) => {
      delete storageMap[key];
    },
    clear: () => {
      storageMap = {};
    },
  });
  mockInvoke.mockImplementation((cmd: string) => {
    if (cmd === "begin_update_drain") return Promise.resolve(true);
    if (cmd === "cancel_update_drain") return Promise.resolve({ draining: false, activeCount: 0 });
    if (cmd === "get_tailscale_status") return Promise.resolve([]);
    if (cmd === "get_incoming_files") return Promise.resolve([]);
    if (cmd === "get_recent_receipts") {
      return Promise.resolve({ receipts: [], nextSinceSeq: 0, hasMore: false, reset: false });
    }
    if (cmd === "staging_recovery_scan") return Promise.resolve({ dirs: [] });
    if (cmd === "get_default_download_dir") return Promise.resolve("/tmp/save");
    if (cmd === "validate_save_dir") return Promise.resolve("/tmp/save");
    return Promise.resolve(undefined);
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("U2 update pipeline frontend fixes", () => {
  it("shares cancellation cleanup so a delayed cancel cannot reopen a subsequent drain", async () => {
    const frontendGate = deferred<void>();
    const cancellation = deferred<unknown>();
    mockInvoke.mockImplementation((cmd: string) => cmd === "cancel_update_drain" ? cancellation.promise : Promise.resolve(true));
    const upd = makeUpdate();
    mockCheckUpdate.mockResolvedValue(upd);
    const resume = vi.fn();
    const h = renderHook(() => useUpdater({
      beginFrontendDrain: () => frontendGate.promise,
      cancelFrontendDrain: resume,
      flushTransferPersistence: vi.fn(),
    }));
    await waitFor(() => expect(h.result.current.status).toBe("available"));
    let download!: Promise<void>;
    act(() => { download = h.result.current.download(); });
    await waitFor(() => expect(h.result.current.status).toBe("draining"));
    let cancel!: Promise<void>;
    await act(async () => {
      cancel = h.result.current.cancelDrain();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(mockInvoke.mock.calls.filter(([cmd]) => cmd === "cancel_update_drain")).toHaveLength(1);
    await act(async () => { await h.result.current.apply(); });
    expect(upd.install).not.toHaveBeenCalled();
    expect(resume).not.toHaveBeenCalled();
    await act(async () => { cancellation.resolve(undefined); await Promise.all([cancel, download]); });
    expect(resume).toHaveBeenCalledTimes(1);
    frontendGate.resolve();
  });

  it("drains manual and automatic receives, catch-up, staging and inbox retries before closing backend admission", async () => {
    const gates = new Map<string, ReturnType<typeof deferred<string>>>();
    const catchUpGate = deferred<unknown[]>();
    let holdCatchUp = false;
    mockInvoke.mockImplementation((cmd: string, args?: Record<string, string>) => {
      if (["accept_file", "recover_staging_files", "discard_staging_dir"].includes(cmd)) {
        const key = args?.name ?? args?.path ?? cmd;
        const gate = deferred<string>();
        gates.set(key, gate);
        return gate.promise;
      }
      if (cmd === "begin_update_drain") return Promise.resolve(true);
      if (cmd === "get_incoming_files") return holdCatchUp ? catchUpGate.promise : Promise.resolve([]);
      if (cmd === "get_recent_receipts") return Promise.resolve({ receipts: [], nextSinceSeq: 0, hasMore: false, reset: false });
      if (cmd === "staging_recovery_scan") return Promise.resolve({ dirs: [] });
      return Promise.resolve(undefined);
    });
    const upd = makeUpdate();
    mockCheckUpdate.mockResolvedValue(upd);
    const settings = { ...DEFAULT_SETTINGS, saveDirectory: "/tmp/save", autoAccept: true };
    const settingsRef = { current: settings };
    const bridge = { current: null as import("../useIncomingFiles").IncomingBridge | null };
    const h = renderHook(() => {
      const transfers = useTransfers({ settingsRef, onSendErrorRef: { current: undefined }, incomingBridgeRef: bridge });
      const incoming = useIncomingFiles({ settings, settingsRef, hydrated: true, appendTransfers: (records) => transfers.setTransfers((prev) => [...records, ...prev]) });
      bridge.current = {
        ...incoming.bridgeRef.current,
        incomingFor: (name: string) =>
          name === "retry"
            ? { name: "retry", size: 1, landingId: "lid-retry" }
            : incoming.bridgeRef.current.incomingFor?.(name),
      };
      const receipts = useReceipts({ settings, incomingBridgeRef: bridge });
      const updater = useUpdater({
        beginFrontendDrain: async () => { await Promise.all([transfers.beginFrontendDrain(), incoming.beginFrontendDrain(), receipts.beginFrontendDrain()]); },
        cancelFrontendDrain: () => { transfers.cancelFrontendDrain(); incoming.cancelFrontendDrain(); receipts.cancelFrontendDrain(); },
        flushTransferPersistence: transfers.flushTransferPersistence,
      });
      return { transfers, incoming, receipts, updater };
    });
    await waitFor(() => expect(h.result.current.updater.status).toBe("available"));
    const work: Promise<unknown>[] = [];
    await act(async () => {
      work.push(h.result.current.transfers.acceptFile("manual"));
      work.push(
        h.result.current.receipts.retryInbox({
          receiptId: "rcpt-retry",
          filename: "retry",
          landingId: "lid-retry",
        }),
      );
      work.push(h.result.current.receipts.recoverStaging("/recover"));
      work.push(h.result.current.receipts.discardStaging("/discard"));
      for (const listener of mockListeners["incoming-files-changed"] ?? []) listener({ payload: [{ name: "auto", size: 1 }] });
      await Promise.resolve();
    });
    expect([...gates.keys()].sort()).toEqual(["/discard", "/recover", "auto", "manual", "retry"]);
    holdCatchUp = true;
    act(() => { work.push(Promise.resolve(h.result.current.incoming.bridgeRef.current.refreshIncoming())); });
    await act(async () => { await Promise.resolve(); });
    let download!: Promise<void>;
    act(() => { download = h.result.current.updater.download(); });
    await waitFor(() => expect(h.result.current.updater.status).toBe("draining"));
    await act(async () => {
      await h.result.current.transfers.acceptFile("blocked-manual");
      await h.result.current.receipts.retryInbox({
        receiptId: "rcpt-blocked",
        filename: "blocked-retry",
        landingId: "lid-blocked",
      });
      await h.result.current.receipts.recoverStaging("/blocked");
    });
    expect(gates.size).toBe(5);
    expect(mockInvoke.mock.calls.some(([cmd]) => cmd === "begin_update_drain")).toBe(false);
    await act(async () => {
      for (const [name, gate] of gates) gate.resolve(`/saved/${name}`);
      await Promise.all(work.slice(0, -1));
    });
    expect(mockInvoke.mock.calls.some(([cmd]) => cmd === "begin_update_drain")).toBe(false);
    await act(async () => {
      catchUpGate.resolve([]);
      await Promise.all(work);
      await download;
    });
    expect(upd.install).toHaveBeenCalledTimes(1);
    expect(JSON.parse(storageMap["taildrop-transfers"]).data.map((r: { filename: string }) => r.filename).sort()).toEqual(["auto", "manual"]);
  });

  it("blocks apply and relaunch when transfer persistence still fails after quota pruning", async () => {
    const upd = makeUpdate();
    mockCheckUpdate.mockResolvedValue(upd);
    const h = renderHook(() => {
      const transfers = useTransfers({
        settingsRef: { current: DEFAULT_SETTINGS },
        onSendErrorRef: { current: undefined },
        incomingBridgeRef: { current: null },
      });
      const updater = useUpdater(transfers);
      return { transfers, updater };
    });
    await waitFor(() => expect(h.result.current.updater.status).toBe("available"));
    await act(async () => { await h.result.current.transfers.sendFile(makePeer(), ["/complete"]); });
    const write = vi.spyOn(localStorage, "setItem").mockImplementation(() => {
      throw new DOMException("storage is full", "QuotaExceededError");
    });
    await act(async () => { await h.result.current.updater.download(); });
    expect(h.result.current.updater.errorStep).toBe("apply");
    expect(upd.install).not.toHaveBeenCalled();
    write.mockRestore();
    await act(async () => { await h.result.current.updater.apply(); });
    expect(h.result.current.updater.status).toBe("ready");
    vi.spyOn(localStorage, "setItem").mockImplementation(() => {
      throw new DOMException("storage is full", "QuotaExceededError");
    });
    await act(async () => { await h.result.current.updater.install(); });
    expect(h.result.current.updater.errorStep).toBe("relaunch");
    expect(mockRelaunch).not.toHaveBeenCalled();
  });

  it("#10 & #11: passes native timeouts and disposes Update handles on replace, dismiss, unmount, and deferred in-flight unmount", async () => {
    const first = makeUpdate({ version: "0.19.0" });
    const second = makeUpdate({ version: "0.19.1" });
    const thirdGate = deferred<MockUpdateHandle>();
    const third = makeUpdate({
      version: "0.19.2",
      close: vi.fn().mockRejectedValue(new Error("already closed")),
    });

    mockCheckUpdate
      .mockResolvedValueOnce(first)
      .mockResolvedValueOnce(second)
      .mockReturnValueOnce(thirdGate.promise);

    const { result, unmount } = renderHook(() => useUpdater());
    await waitFor(() => expect(result.current.status).toBe("available"));
    expect(mockCheckUpdate).toHaveBeenCalledWith({ timeout: CHECK_TIMEOUT_MS });

    // Re-check disposes the replaced handle `first`.
    await act(async () => {
      await result.current.check();
    });
    expect(first.close).toHaveBeenCalledTimes(1);
    expect(result.current.version).toBe("0.19.1");

    // Dismiss disposes `second`.
    await act(async () => {
      result.current.dismiss();
      await Promise.resolve();
    });
    expect(second.close).toHaveBeenCalledTimes(1);
    expect(result.current.status).toBe("idle");

    // Start check #3, unmount BEFORE it resolves -> late Update MUST be closed on arrival!
    act(() => {
      void result.current.check();
    });
    unmount();
    await act(async () => {
      thirdGate.resolve(third);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(third.close).toHaveBeenCalledTimes(1);

    // Deferred disposal when unmounting mid-download: close() waits until native download settles.
    const dlGate = deferred<void>();
    const fourth = makeUpdate({
      version: "0.19.3",
      download: vi.fn().mockImplementation((_cb, opts) => {
        expect(opts).toEqual({ timeout: DOWNLOAD_TIMEOUT_MS });
        return dlGate.promise;
      }),
    });
    mockCheckUpdate.mockResolvedValueOnce(fourth);
    const secondHook = renderHook(() => useUpdater());
    await waitFor(() => expect(secondHook.result.current.status).toBe("available"));

    act(() => {
      void secondHook.result.current.download();
    });
    await waitFor(() => expect(fourth.download).toHaveBeenCalledTimes(1));

    secondHook.unmount();
    // Native download still running -> must NOT close prematurely!
    expect(fourth.close).not.toHaveBeenCalled();

    await act(async () => {
      dlGate.reject(new Error("aborted"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(fourth.close).toHaveBeenCalledTimes(1);
  });

  it("#9 & #12: separates download, apply, and relaunch stages with fresh-check download retry and retained-bytes apply retry", async () => {
    const stale = makeUpdate({
      version: "0.19.0",
      download: vi.fn().mockRejectedValue(new Error("signature verification failed")),
    });
    const fresh = makeUpdate({
      version: "0.19.1",
      download: vi.fn().mockResolvedValue(undefined),
      install: vi
        .fn()
        .mockRejectedValueOnce(new Error("bundle locked"))
        .mockResolvedValueOnce(undefined),
    });
    mockCheckUpdate.mockResolvedValueOnce(stale).mockResolvedValueOnce(fresh);
    mockRelaunch
      .mockRejectedValueOnce(new Error("spawn failed"))
      .mockResolvedValueOnce(undefined);

    const { result } = renderHook(() => useUpdater());
    await waitFor(() => expect(result.current.status).toBe("available"));

    // 1. Download fails -> errorStep === "download".
    await act(async () => {
      await result.current.download();
    });
    expect(result.current.status).toBe("error");
    expect(result.current.errorStep).toBe("download");

    // 2. Retrying download MUST perform a fresh check, dispose `stale`, download `fresh`,
    //    then attempt apply -> apply fails with errorStep === "apply" (NOT "download")!
    await act(async () => {
      await result.current.download();
    });
    expect(stale.close).toHaveBeenCalledTimes(1);
    expect(fresh.download).toHaveBeenCalledTimes(1);
    expect(fresh.install).toHaveBeenCalledTimes(1);
    expect(result.current.status).toBe("error");
    expect(result.current.errorStep).toBe("apply");
    expect(fresh.close).not.toHaveBeenCalled(); // verified bytes retained for apply retry!

    // 3. Retrying apply() retries install() WITHOUT re-downloading!
    await act(async () => {
      await result.current.apply();
    });
    expect(fresh.download).toHaveBeenCalledTimes(1);
    expect(fresh.install).toHaveBeenCalledTimes(2);
    expect(result.current.status).toBe("ready");
    expect(fresh.close).toHaveBeenCalledTimes(1);

    // 4. Relaunch failure sets errorStep === "relaunch" and retries relaunch() without install().
    await act(async () => {
      await result.current.install();
    });
    expect(result.current.status).toBe("error");
    expect(result.current.errorStep).toBe("relaunch");

    await act(async () => {
      await result.current.install();
    });
    expect(mockRelaunch).toHaveBeenCalledTimes(2);
    expect(fresh.install).toHaveBeenCalledTimes(2);
  });

  it("#13: missing or zero contentLength renders indeterminate progress without misleading 0%", async () => {
    const dlGate = deferred<void>();
    let emitProgress!: (e: { event: string; data?: Record<string, number | undefined> }) => void;
    const upd = makeUpdate({
      download: vi.fn().mockImplementation((onEvent) => {
        emitProgress = onEvent;
        return dlGate.promise;
      }),
    });
    mockCheckUpdate.mockResolvedValueOnce(upd);

    const { result } = renderHook(() => useUpdater());
    await waitFor(() => expect(result.current.status).toBe("available"));

    act(() => {
      void result.current.download();
    });
    await waitFor(() => expect(result.current.status).toBe("downloading"));

    act(() => {
      emitProgress({ event: "Started", data: { contentLength: 0 } });
      emitProgress({ event: "Progress", data: { chunkLength: 4096 } });
    });
    expect(result.current.progress).toBeUndefined();

    // Render Settings with this indeterminate state -> <progress> must omit `value` and never show "0%".
    render(
      <ToastProvider>
        <Settings
          settings={{ ...DEFAULT_SETTINGS, saveDirectory: "/tmp/save" }}
          allPeers={[]}
          onUpdate={() => {}}
          onClose={() => {}}
          updater={result.current as UseUpdaterApi}
        />
      </ToastProvider>,
    );
    const bar = screen.getByRole("progressbar", { name: "Update download progress" });
    expect(bar.hasAttribute("value")).toBe(false);
    const footer = document.querySelector(".settings-footer") as HTMLElement;
    expect(footer.textContent).not.toContain("0%");

    await act(async () => {
      dlGate.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
  });

  it("#14: starting download after dismissing available toast creates progress toast once and does not recreate it per chunk", async () => {
    const dlGate = deferred<void>();
    let emitProgress!: (e: { event: string; data?: Record<string, number> }) => void;
    const upd = makeUpdate({
      version: "0.19.5",
      download: vi.fn().mockImplementation((onEvent) => {
        emitProgress = onEvent;
        return dlGate.promise;
      }),
    });
    mockCheckUpdate.mockResolvedValueOnce(upd);

    render(<App />);

    // Wait for available toast, then dismiss it.
    await waitFor(() => expect(screen.getByText(/TailDrop 0\.19\.5 is available/i)).toBeTruthy());
    fireEvent.click(screen.getByRole("button", { name: /dismiss/i }));
    await waitFor(() => expect(screen.queryByText(/TailDrop 0\.19\.5 is available/i)).toBeNull());

    // Open Settings and trigger Download & Install -> progress toast MUST be created!
    fireEvent.click(screen.getByRole("button", { name: /settings/i }));
    const dlBtn = await screen.findByRole("button", { name: "Download & Install" });
    fireEvent.click(dlBtn);

    await waitFor(() => expect(document.querySelector(".toast")?.textContent).toContain("Downloading update"));

    // Dismiss the running progress toast, then send progress chunks -> toast must NOT be recreated!
    const dismissToastBtn = document.querySelector(".toast button[aria-label]") as HTMLButtonElement;
    expect(dismissToastBtn).toBeTruthy();
    fireEvent.click(dismissToastBtn);
    await waitFor(() => expect(document.querySelector(".toast")).toBeNull());

    act(() => {
      emitProgress({ event: "Started", data: { contentLength: 100 } });
      emitProgress({ event: "Progress", data: { chunkLength: 30 } });
      emitProgress({ event: "Progress", data: { chunkLength: 40 } });
    });
    expect(document.querySelector(".toast")).toBeNull();

    await act(async () => {
      dlGate.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
  });

  it("#3: two-phase drain completes >3 (5) queued/active sends before backend drain & install, flushes persistence synchronously before install, and cancel reopens admission", async () => {
    vi.useFakeTimers();
    const events: string[] = [];
    const sendGates: Array<{ path: string; gate: ReturnType<typeof deferred<string>> }> = [];
    const backendDrainGate = deferred<boolean>();

    mockInvoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "send_file") {
        const path = String(args?.filePath ?? "");
        events.push(`send_start:${path}`);
        const gate = deferred<string>();
        sendGates.push({ path, gate });
        return gate.promise;
      }
      if (cmd === "begin_update_drain") {
        events.push("begin_update_drain");
        return backendDrainGate.promise;
      }
      if (cmd === "cancel_update_drain") {
        events.push("cancel_update_drain");
        return Promise.resolve({ draining: false, activeCount: 0 });
      }
      return Promise.resolve(undefined);
    });

    let persistedAtInstall: string | null = null;
    const upd = makeUpdate({
      version: "0.20.0",
      download: vi.fn().mockResolvedValue(undefined),
      install: vi.fn().mockImplementation(async () => {
        events.push("update_install");
        persistedAtInstall = localStorage.getItem("taildrop-transfers");
      }),
    });
    mockCheckUpdate.mockResolvedValueOnce(upd);

    const settingsRef = { current: { ...DEFAULT_SETTINGS, saveDirectory: "/tmp/save" } };
    const onSendErrorRef = { current: undefined };
    const incomingBridgeRef = { current: null };

    const { result } = renderHook(() => {
      const transfers = useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef,
      });
      const updater = useUpdater({
        beginFrontendDrain: transfers.beginFrontendDrain,
        cancelFrontendDrain: transfers.cancelFrontendDrain,
        flushTransferPersistence: transfers.flushTransferPersistence,
      });
      return { transfers, updater };
    });

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.updater.status).toBe("available");

    // Enqueue 5 sends (> 3 concurrency cap: 3 in-flight in Rust, 2 queued in sendQueueRef).
    const peer = makePeer();
    let batchPromise!: Promise<void>;
    act(() => {
      batchPromise = result.current.transfers.sendFile(peer, ["/f1", "/f2", "/f3", "/f4", "/f5"]);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(sendGates).toHaveLength(3);

    // Start update download -> downloads verified bytes, then enters Phase A drain.
    let updatePromise!: Promise<void>;
    act(() => {
      updatePromise = result.current.updater.download();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.updater.status).toBe("draining");
    // Backend drain MUST NOT have started yet while frontend queued sends remain!
    expect(events).not.toContain("begin_update_drain");
    expect(upd.install).not.toHaveBeenCalled();

    // New send submitted during drain MUST be refused (never sent to Rust).
    await act(async () => {
      await result.current.transfers.sendFile(peer, ["/f6-blocked"]);
    });
    expect(events).not.toContain("send_start:/f6-blocked");

    // Settle all 5 already-accepted sends (3 active + 2 queued in sendQueueRef).
    for (let i = 0; i < 5; i += 1) {
      await act(async () => {
        sendGates[i].gate.resolve("ok");
        await Promise.resolve();
        await Promise.resolve();
      });
    }
    await act(async () => {
      await batchPromise;
    });

    // All 5 sends dispatched BEFORE begin_update_drain!
    expect(sendGates.map((g) => g.path)).toEqual(["/f1", "/f2", "/f3", "/f4", "/f5"]);
    expect(events).toContain("begin_update_drain");
    expect(upd.install).not.toHaveBeenCalled();

    // Complete backend drain WITHOUT advancing the 500ms persistence debounce timer!
    await act(async () => {
      backendDrainGate.resolve(true);
      await updatePromise;
    });

    expect(upd.install).toHaveBeenCalledTimes(1);
    expect(events.indexOf("begin_update_drain")).toBeLessThan(events.indexOf("update_install"));
    // Synchronous post-drain flush MUST have written all 5 settled "success" records before install()!
    expect(persistedAtInstall).not.toBeNull();
    const parsed = JSON.parse(persistedAtInstall!) as { data: Array<{ filename: string; status: string }> };
    expect(parsed.data).toHaveLength(5);
    expect(parsed.data.every((r) => r.status === "success")).toBe(true);

    // Also verify cancelDrain during Phase A re-opens frontend & backend admission!
    const upd2 = makeUpdate({ version: "0.20.1" });
    mockCheckUpdate.mockResolvedValueOnce(upd2);
    // Use a fresh hook instance to test cancel during Phase A drain.
    const h2 = renderHook(() => {
      const transfers = useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef,
      });
      const updater = useUpdater({
        beginFrontendDrain: transfers.beginFrontendDrain,
        cancelFrontendDrain: transfers.cancelFrontendDrain,
        flushTransferPersistence: transfers.flushTransferPersistence,
      });
      return { transfers, updater };
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    act(() => {
      void h2.result.current.transfers.sendFile(peer, ["/hold"]);
    });
    await act(async () => {
      await Promise.resolve();
    });
    act(() => {
      void h2.result.current.updater.download();
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(h2.result.current.updater.status).toBe("draining");

    await act(async () => {
      await h2.result.current.updater.cancelDrain();
    });
    expect(h2.result.current.updater.status).toBe("downloaded");
    expect(upd2.install).not.toHaveBeenCalled();

    // Admission reopened: a new send dispatches cleanly!
    act(() => {
      void h2.result.current.transfers.sendFile(peer, ["/after-cancel"]);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(events).toContain("send_start:/after-cancel");
  });
});
