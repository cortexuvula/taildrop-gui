// @vitest-environment jsdom
//
// Planned integration tests for U4 (transfer-pipeline-fixes):
// Covers findings #6, #7, #16 (frontend), #36, #37, #38, #39, #40 (frontend), #41.
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, renderHook, act, fireEvent, screen } from "@testing-library/react";
import { useIncomingFiles } from "../useIncomingFiles";
import { useTransfers, pruneTransferHistory } from "../useTransfers";
import { useReceipts } from "../useReceipts";
import { usePeers } from "../usePeers";
import { useBrowserTransfers } from "../useBrowserTransfers";
import { DEFAULT_SETTINGS } from "../useSettings";
import { TransferQueue } from "../../components/browser/TransferQueue";
import type {
  AppSettings,
  IncomingFile,
  Peer,
  TransferReceipt,
  TransferRecord,
} from "../../types";
import type { CopyEvent, CopyJobSnapshot } from "../../types/browser";

const invokeMock = vi.hoisted(() => vi.fn());
const listeners = vi.hoisted(
  () => ({}) as Record<string, Array<(e: { payload: unknown }) => void>>,
);
const focusHandlers = vi.hoisted(
  () => [] as Array<(e: { payload: boolean }) => void>,
);

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
    listeners[event] ??= [];
    listeners[event].push(handler);
    return () => {
      listeners[event] = (listeners[event] ?? []).filter((h) => h !== handler);
    };
  },
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onFocusChanged: async (handler: (e: { payload: boolean }) => void) => {
      focusHandlers.push(handler);
      return () => {
        const idx = focusHandlers.indexOf(handler);
        if (idx >= 0) focusHandlers.splice(idx, 1);
      };
    },
  }),
}));

vi.mock("@tauri-apps/plugin-notification", () => ({
  isPermissionGranted: async () => true,
  requestPermission: async () => "granted",
  sendNotification: vi.fn(),
}));

function emitEvent(event: string, payload: unknown) {
  for (const h of [...(listeners[event] ?? [])]) {
    h({ payload });
  }
}

function emitFocus(focused = true) {
  for (const h of [...focusHandlers]) {
    h({ payload: focused });
  }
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

function makeSettings(overrides: Partial<AppSettings> = {}): AppSettings {
  return { ...DEFAULT_SETTINGS, saveDirectory: "/tmp/save", ...overrides };
}

function makePeer(overrides: Partial<Peer> = {}): Peer {
  return {
    id: "peer-1",
    public_key: "nodekey:1234",
    hostname: "studio",
    display_name: "Studio",
    machine_name: "studio",
    dns_name: "studio.tailnet.ts.net",
    os: "macOS",
    online: true,
    is_self: false,
    is_exit_node: false,
    ips: ["100.64.0.1"],
    ...overrides,
  };
}

function makeCopyJob(overrides: Partial<CopyJobSnapshot> = {}): CopyJobSnapshot {
  return {
    id: 1,
    request: {
      srcTarget: "local",
      srcDir: "/tmp/src",
      srcUser: null,
      names: ["big.bin"],
      dstTarget: "studio",
      dstDir: "/tmp/dst",
      dstUser: null,
      replace: false,
    },
    label: "big.bin → studio:/tmp/dst",
    state: "running",
    pct: 10,
    rate: "1 MB/s",
    file: "big.bin",
    skipped: 0,
    created: 1000,
    rev: 1,
    ...overrides,
  };
}

let storageMap: Record<string, string> = {};

beforeEach(() => {
  invokeMock.mockReset();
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
  for (const k of Object.keys(listeners)) delete listeners[k];
  focusHandlers.length = 0;
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("U4 transfer pipeline fixes", () => {
  it("#6: identity-aware suppression rearms on disappearance, distinct arrival, and expiry refresh", async () => {
    vi.useFakeTimers();
    let inbox: IncomingFile[] = [];
    let getIncomingCalls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_incoming_files") {
        getIncomingCalls += 1;
        return Promise.resolve(inbox);
      }
      if (cmd === "accept_file") return Promise.resolve("/tmp/save/report.pdf");
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ autoAccept: false });
    const settingsRef = { current: settings };
    const { result } = renderHook(() =>
      useIncomingFiles({
        settings,
        settingsRef: settingsRef as never,
        hydrated: true,
        appendTransfers: () => {},
      }),
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });

    // Arrive report.pdf (size 100, Alice), accept via bridge.runAccept
    act(() => {
      emitEvent("incoming-files-changed", [
        { name: "report.pdf", size: 100, peerName: "Alice" },
      ]);
    });
    expect(result.current.incomingFiles.map((f) => f.name)).toEqual(["report.pdf"]);

    await act(async () => {
      await result.current.bridgeRef.current.runAccept("report.pdf", () =>
        Promise.resolve("/tmp/save/report.pdf"),
      );
    });
    expect(result.current.incomingFiles).toEqual([]);

    // Same identity immediately after accept stays suppressed (poll race guard).
    act(() => {
      emitEvent("incoming-files-changed", [
        { name: "report.pdf", size: 100, peerName: "Alice" },
      ]);
    });
    expect(result.current.incomingFiles).toEqual([]);

    // Distinct identity (size 250) without empty gap immediately rearms & surfaces.
    act(() => {
      emitEvent("incoming-files-changed", [
        { name: "report.pdf", size: 250, peerName: "Alice" },
      ]);
    });
    expect(result.current.incomingFiles).toEqual([
      { name: "report.pdf", size: 250, peerName: "Alice" },
    ]);

    // Accept the 250-byte version, then observe an empty snapshot -> immediate rearm
    // even for the exact same name/size/peer!
    await act(async () => {
      await result.current.bridgeRef.current.runAccept("report.pdf", () =>
        Promise.resolve("/tmp/save/report.pdf"),
      );
    });
    act(() => {
      emitEvent("incoming-files-changed", []);
    });
    act(() => {
      emitEvent("incoming-files-changed", [
        { name: "report.pdf", size: 250, peerName: "Alice" },
      ]);
    });
    expect(result.current.incomingFiles).toEqual([
      { name: "report.pdf", size: 250, peerName: "Alice" },
    ]);

    // Expiry refresh: accept stale.bin, backend keeps returning stale.bin with no
    // further events -> after 30s suppression expires and forces authoritative refresh.
    inbox = [{ name: "stale.bin", size: 50, peerName: "Bob" }];
    act(() => {
      emitEvent("incoming-files-changed", inbox);
    });
    await act(async () => {
      await result.current.bridgeRef.current.runAccept("stale.bin", () =>
        Promise.resolve("/tmp/save/stale.bin"),
      );
    });
    const callsBeforeExpiry = getIncomingCalls;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_050);
    });
    expect(getIncomingCalls).toBeGreaterThan(callsBeforeExpiry);
    expect(result.current.incomingFiles).toEqual([
      { name: "stale.bin", size: 50, peerName: "Bob" },
    ]);
  });

  it("#7: overlapping auto-accept, manual accept, and receipt retry share one claim", async () => {
    const acceptCalls: Array<{ name: string }> = [];
    const acceptGate = deferred<string>();
    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "get_incoming_files") return Promise.resolve([]);
      if (cmd === "get_recent_receipts") {
        return Promise.resolve({ receipts: [], nextSinceSeq: 0, hasMore: false, reset: false });
      }
      if (cmd === "staging_recovery_scan") return Promise.resolve({ dirs: [] });
      if (cmd === "accept_file") {
        acceptCalls.push({ name: String(args?.name ?? "") });
        return acceptGate.promise;
      }
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ autoAccept: true });
    const settingsRef = { current: settings };
    const onSendErrorRef = { current: undefined };

    const { result } = renderHook(() => {
      const incoming = useIncomingFiles({
        settings,
        settingsRef: settingsRef as never,
        hydrated: true,
        appendTransfers: () => {},
      });
      const transfers = useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef: incoming.bridgeRef,
      });
      const receipts = useReceipts({
        settings,
        incomingBridgeRef: incoming.bridgeRef,
      });
      return { incoming, transfers, receipts };
    });

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Auto-accept claims shared.zip; immediately race manual acceptFile AND retryInbox.
    let manualPromise!: Promise<string | undefined>;
    let retryPromise!: Promise<void>;
    await act(async () => {
      emitEvent("incoming-files-changed", [
        { name: "shared.zip", size: 1024, peerName: "Mac", landingId: "lid-shared" },
      ]);
      manualPromise = result.current.transfers.acceptFile("shared.zip");
      retryPromise = result.current.receipts.retryInbox({
        receiptId: "rcpt-shared",
        filename: "shared.zip",
        landingId: "lid-shared",
      });
      await Promise.resolve();
      await Promise.resolve();
    });

    // Exactly ONE backend accept_file invocation occurred across all three callers!
    expect(acceptCalls).toEqual([{ name: "shared.zip" }]);

    await act(async () => {
      acceptGate.resolve("/tmp/save/shared.zip");
      const [manualPath] = await Promise.all([manualPromise, retryPromise]);
      expect(manualPath).toBe("/tmp/save/shared.zip");
    });
    expect(acceptCalls).toHaveLength(1);
  });

  it("#16 frontend: live transfer-receipt events use sequence-aware mergeReceipts", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_recent_receipts") {
        return Promise.resolve({ receipts: [], nextSinceSeq: 0, hasMore: false, reset: false });
      }
      if (cmd === "staging_recovery_scan") return Promise.resolve({ dirs: [] });
      return Promise.resolve(undefined);
    });

    const settings = makeSettings();
    const { result } = renderHook(() => useReceipts({ settings }));

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    const newer: TransferReceipt = {
      seq: 10,
      id: "rcpt-1",
      filename: "archive.tar",
      savedName: "archive.tar",
      savedPath: "/tmp/save/archive.tar",
      size: 1024,
      peerName: "Studio",
      direction: "received",
      status: "saved",
      receiveId: "rcv-10",
      timestamp: 2000,
      recovery: { kind: "none" },
    };
    const older: TransferReceipt = {
      seq: 8,
      id: "rcpt-1",
      filename: "archive.tar",
      savedName: "",
      savedPath: "",
      size: 1024,
      peerName: "Studio",
      direction: "received",
      status: "failed",
      error: "stale failure",
      timestamp: 1000,
      recovery: { kind: "inbox" },
    };

    act(() => {
      emitEvent("transfer-receipt", newer);
      emitEvent("transfer-receipt", older);
    });

    expect(result.current.receipts).toHaveLength(1);
    expect(result.current.receipts[0].seq).toBe(10);
    expect(result.current.receipts[0].status).toBe("saved");
    expect(result.current.receipts[0].receiveId).toBe("rcv-10");
  });

  it("#36: overlapping catch-ups coalesce and stale responses never overwrite newer events", async () => {
    const firstCatchUp = deferred<IncomingFile[]>();
    const secondCatchUp = deferred<IncomingFile[]>();
    let catchUpCalls = 0;

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_incoming_files") {
        catchUpCalls += 1;
        return catchUpCalls === 1 ? firstCatchUp.promise : secondCatchUp.promise;
      }
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ autoAccept: false });
    const settingsRef = { current: settings };
    const { result } = renderHook(() =>
      useIncomingFiles({
        settings,
        settingsRef: settingsRef as never,
        hydrated: true,
        appendTransfers: () => {},
      }),
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Mount triggered 1 catch-up. Burst of focus/refresh calls must coalesce (still 1 in-flight).
    act(() => {
      emitFocus(true);
      emitFocus(true);
      void result.current.bridgeRef.current.refreshIncoming();
    });
    expect(catchUpCalls).toBe(1);

    // A fresh incoming-files-changed event arrives BEFORE the slow catch-up finishes.
    act(() => {
      emitEvent("incoming-files-changed", [
        { name: "fresh.txt", size: 42, peerName: "PeerA" },
      ]);
    });
    expect(result.current.incomingFiles.map((f) => f.name)).toEqual(["fresh.txt"]);

    // Now the stale first catch-up resolves with [] — it must NOT wipe fresh.txt!
    await act(async () => {
      firstCatchUp.resolve([]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.incomingFiles.map((f) => f.name)).toEqual(["fresh.txt"]);

    // Coalesced follow-up runs at most once (2 total, not 4).
    expect(catchUpCalls).toBe(2);
    await act(async () => {
      secondCatchUp.resolve([{ name: "fresh.txt", size: 42, peerName: "PeerA" }]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.incomingFiles.map((f) => f.name)).toEqual(["fresh.txt"]);
  });

  it("#37: browser transfer queue surfaces snapshot errors, retries with backoff, and exposes Retry control", async () => {
    vi.useFakeTimers();
    let calls = 0;
    const job = makeCopyJob({ id: 7, state: "running", pct: 40, rev: 2 });
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "browser_copy_jobs") {
        calls += 1;
        if (calls <= 2) {
          return Promise.reject({ kind: "unreachable", message: "daemon busy" });
        }
        return Promise.resolve([job]);
      }
      return Promise.resolve(undefined);
    });

    const { result } = renderHook(() => useBrowserTransfers());

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });
    expect(result.current.snapshotError).toContain("daemon busy");

    // Verify TransferQueue renders the alert and Retry queue refresh button.
    const onRefresh = vi.fn(() => {
      void result.current.resync();
    });
    render(
      <TransferQueue
        jobs={result.current.jobs}
        nameFor={(t) => t}
        onCancel={() => {}}
        onReplace={() => {}}
        onDismiss={() => {}}
        snapshotError={result.current.snapshotError}
        onRefresh={onRefresh}
      />,
    );
    expect(screen.getByRole("alert").textContent).toContain("daemon busy");
    fireEvent.click(screen.getByRole("button", { name: "Retry queue refresh" }));
    expect(onRefresh).toHaveBeenCalledTimes(1);

    // Bounded exponential backoff recovers automatically without needing another manual click.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_500);
    });
    expect(result.current.snapshotError).toBeNull();
    expect(result.current.jobs.map((j) => j.id)).toEqual([7]);
  });

  it("#38: overlapping sendFile drops enforce one hook-lifetime 3-slot semaphore", async () => {
    let active = 0;
    let peak = 0;
    const gates: Array<{ id: string; gate: ReturnType<typeof deferred<void>> }> = [];

    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "send_file") {
        active += 1;
        peak = Math.max(peak, active);
        const gate = deferred<void>();
        gates.push({ id: String(args?.filePath ?? ""), gate });
        return gate.promise.finally(() => {
          active -= 1;
        });
      }
      return Promise.resolve(undefined);
    });

    const settingsRef = { current: makeSettings() };
    const onSendErrorRef = { current: vi.fn() };
    const incomingBridgeRef = { current: null };

    const { result } = renderHook(() =>
      useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef,
      }),
    );

    const peer = makePeer();
    let p1!: Promise<void>;
    let p2!: Promise<void>;
    let p3!: Promise<void>;
    act(() => {
      p1 = result.current.sendFile(peer, ["/a1", "/a2", "/a3"]);
      p2 = result.current.sendFile(peer, ["/b1", "/b2", "/b3"]);
      p3 = result.current.sendFile(peer, ["/c1", "/c2"]);
    });

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Across 3 overlapping calls totaling 8 files, at most 3 are in flight.
    expect(peak).toBe(3);
    expect(gates).toHaveLength(3);

    // Fail one and succeed the rest — every slot releases cleanly.
    let idx = 0;
    while (idx < 8) {
      await act(async () => {
        const current = gates[idx];
        expect(current).toBeDefined();
        if (idx === 1) current.gate.reject(new Error("boom"));
        else current.gate.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(peak).toBeLessThanOrEqual(3);
      idx += 1;
    }

    await act(async () => {
      await Promise.all([p1, p2, p3]);
    });
    expect(active).toBe(0);
    expect(peak).toBe(3);
    expect(onSendErrorRef.current).toHaveBeenCalledTimes(1);
  });

  it("#39: active transfers are never evicted by the 200-row completed history cap or quota pruning", async () => {
    const completedSeed: TransferRecord[] = Array.from({ length: 200 }, (_, i) => ({
      id: `old-${i}`,
      filename: `old-${i}.txt`,
      peerName: "Studio",
      direction: "sent",
      timestamp: 1000 + i,
      status: "success",
    }));
    localStorage.setItem("taildrop-transfers", JSON.stringify(completedSeed));

    const sendGates: Array<ReturnType<typeof deferred<void>>> = [];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") {
        const g = deferred<void>();
        sendGates.push(g);
        return g.promise;
      }
      return Promise.resolve(undefined);
    });

    const settingsRef = { current: makeSettings() };
    const onSendErrorRef = { current: undefined };
    const incomingBridgeRef = { current: null };

    const { result } = renderHook(() =>
      useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef,
      }),
    );

    const peer = makePeer();
    const batch = Array.from({ length: 5 }, (_, i) => `/tmp/new-${i}.bin`);
    let sendPromise!: Promise<void>;
    act(() => {
      sendPromise = result.current.sendFile(peer, batch);
    });

    // All 5 active (pending/sending) records coexist with all 200 completed records.
    const activeRows = result.current.transfers.filter(
      (t) => t.status === "pending" || t.status === "sending",
    );
    expect(activeRows).toHaveLength(5);
    expect(result.current.transfers).toHaveLength(205);

    // Quota pruning retains every active record even when shrinking completed history.
    const quotaPruned = pruneTransferHistory(result.current.transfers, 50);
    expect(
      quotaPruned.filter((t) => t.status === "pending" || t.status === "sending"),
    ).toHaveLength(5);
    expect(
      quotaPruned.filter((t) => t.status === "success" || t.status === "error"),
    ).toHaveLength(50);

    // Settle all 5 sends: all 5 newly settled rows MUST survive (oldest completed pruned).
    for (let i = 0; i < 5; i += 1) {
      await act(async () => {
        sendGates[i].resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
    }
    await act(async () => {
      await sendPromise;
    });

    expect(result.current.transfers).toHaveLength(200);
    const names = new Set(result.current.transfers.map((t) => t.filename));
    for (let i = 0; i < 5; i += 1) {
      expect(names.has(`new-${i}.bin`)).toBe(true);
    }
  });

  it("#40 frontend: delayed snapshots never regress newer revisioned or legacy progress/done events", async () => {
    const delayedSnap = deferred<CopyJobSnapshot[]>();
    const legacySnap = deferred<CopyJobSnapshot[]>();
    let mode: "initial" | "delayed" | "after_done" | "legacy" = "initial";

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "browser_copy_jobs") {
        if (mode === "initial") return Promise.resolve([makeCopyJob({ id: 1, rev: 1, pct: 10 })]);
        if (mode === "delayed") {
          mode = "after_done";
          return delayedSnap.promise;
        }
        if (mode === "after_done") {
          return Promise.resolve([makeCopyJob({ id: 1, rev: 3, state: "done", pct: 100 })]);
        }
        return legacySnap.promise;
      }
      return Promise.resolve(undefined);
    });

    const { result } = renderHook(() => useBrowserTransfers());

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.jobs).toHaveLength(1);
    expect(result.current.jobs[0].rev).toBe(1);

    // Start a delayed snapshot while job is at rev 1.
    mode = "delayed";
    let resyncPromise!: Promise<void>;
    act(() => {
      resyncPromise = result.current.resync();
    });

    // Newer live progress (rev 2) and terminal done (rev 3) arrive before delayedSnap settles.
    act(() => {
      const progressEv: CopyEvent = {
        jobId: 1,
        event: "progress",
        pct: 75,
        rate: "20 MB/s",
        file: "big.bin",
        rev: 2,
      };
      emitEvent("browser-copy-event", progressEv);
      const doneEv: CopyEvent = {
        jobId: 1,
        event: "done",
        ok: true,
        pct: 100,
        rev: 3,
      };
      emitEvent("browser-copy-event", doneEv);
    });

    expect(result.current.jobs[0].state).toBe("done");
    expect(result.current.jobs[0].pct).toBe(100);
    expect(result.current.jobs[0].rev).toBe(3);

    // Delayed stale snapshot (rev 1, running 10%) resolves now -> must NOT regress state or pct!
    await act(async () => {
      delayedSnap.resolve([makeCopyJob({ id: 1, rev: 1, state: "running", pct: 10 })]);
      await resyncPromise;
      await Promise.resolve();
    });

    expect(result.current.jobs[0].state).toBe("done");
    expect(result.current.jobs[0].pct).toBe(100);
    expect(result.current.jobs[0].rev).toBe(3);

    // Also test legacy rev-less snapshot vs live progress event arriving after resync start.
    mode = "legacy";
    let legacyPromise!: Promise<void>;
    act(() => {
      legacyPromise = result.current.resync();
      emitEvent("browser-copy-event", {
        jobId: 2,
        event: "progress",
        pct: 68,
        rate: "15 MB/s",
        file: "legacy.iso",
      } satisfies CopyEvent);
    });
    await act(async () => {
      legacySnap.resolve([
        makeCopyJob({ id: 2, rev: undefined, state: "running", pct: 5, rate: "", file: "" }),
      ]);
      await legacyPromise;
      await Promise.resolve();
    });
    const job2 = result.current.jobs.find((j) => j.id === 2);
    expect(job2?.pct).toBe(68);
    expect(job2?.rate).toBe("15 MB/s");
    expect(job2?.file).toBe("legacy.iso");
  });

  it("#41: periodic polls cannot starve valid responses slower than the poll interval", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation((cmd: string) => cmd === "get_tailscale_status"
      ? new Promise<Peer[]>((resolve) => setTimeout(() => resolve([makePeer({ online: false })]), 11_000))
      : Promise.resolve(undefined));
    const { result } = renderHook(() => usePeers(makeSettings({ showOfflineNodes: true })));
    await act(async () => { await vi.advanceTimersByTimeAsync(22_100); });
    expect(result.current.peers).toHaveLength(1);
    expect(result.current.peers[0].online).toBe(false);
    expect(result.current.error).toBeNull();
  });

  it("#41: usePeers coalesces overlapping refreshes, enforces deadline, and rejects superseded responses", async () => {
    vi.useFakeTimers();
    const call1 = deferred<Peer[]>();
    const call2 = deferred<Peer[]>();
    let statusCalls = 0;

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_tailscale_status") {
        statusCalls += 1;
        if (statusCalls === 1) return call1.promise;
        if (statusCalls === 2) return call2.promise;
        return new Promise<Peer[]>(() => {}); // hangs forever to test 15s deadline
      }
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ showOfflineNodes: true });
    const { result } = renderHook(() => usePeers(settings));

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });
    expect(statusCalls).toBe(1);

    // Burst of focus events while call #1 is in flight coalesces to ONE follow-up.
    act(() => {
      emitFocus(true);
      emitFocus(true);
      emitFocus(true);
    });
    expect(statusCalls).toBe(1);

    // Call #1 resolves with stale online=true AFTER focus bumped requestSeq -> MUST be ignored!
    await act(async () => {
      call1.resolve([makePeer({ id: "p1", online: true })]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.peers).toEqual([]);
    expect(statusCalls).toBe(2);

    // Call #2 resolves with newer online=false -> applied cleanly.
    await act(async () => {
      call2.resolve([makePeer({ id: "p1", online: false })]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.peers).toHaveLength(1);
    expect(result.current.peers[0].online).toBe(false);
    expect(result.current.error).toBeNull();

    // Trigger call #3 (hanging) and advance past the 15s deadline -> surfaces timeout error.
    // Note: the 10s poll interval also fires while #3 hangs, coalescing into one follow-up (#4)
    // once #3 times out.
    act(() => {
      emitFocus(true);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_100);
    });
    expect(statusCalls).toBe(4);
    expect(result.current.error).toContain("timed out");
  });
});
