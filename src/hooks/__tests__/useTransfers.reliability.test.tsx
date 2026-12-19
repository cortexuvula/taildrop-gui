// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useTransfers, isTransientSendError, MAX_SEND_ATTEMPTS } from "../useTransfers";
import { DEFAULT_SETTINGS } from "../useSettings";
import type { AppSettings, Peer, TransferRecord } from "../../types";

const invokeMock = vi.hoisted(() => vi.fn());
const listeners = vi.hoisted(
  () => ({}) as Record<string, Array<(e: { payload: unknown }) => void>>,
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

function emitEvent(event: string, payload: unknown) {
  for (const h of [...(listeners[event] ?? [])]) {
    h({ payload });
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

function makePeer(overrides: Partial<Peer> = {}): Peer {
  return {
    id: "peer-studio",
    public_key: "nodekey:abcd",
    hostname: "studio-mac",
    display_name: "Studio Mac",
    machine_name: "studio-mac",
    dns_name: "studio-mac.tail.ts.net",
    os: "macOS",
    online: true,
    is_self: false,
    is_exit_node: false,
    ips: ["100.64.0.9"],
    ...overrides,
  };
}

function makeSettings(): AppSettings {
  return { ...DEFAULT_SETTINGS, saveDirectory: "/tmp/save" };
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
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("useTransfers Phase 1 & 2 reliability features", () => {
  it("classifies transient vs permanent outbound send errors accurately", () => {
    expect(isTransientSendError("connection reset by peer")).toBe(true);
    expect(isTransientSendError("request timed out after 60s")).toBe(true);
    expect(isTransientSendError("network unreachable")).toBe(true);
    expect(isTransientSendError("unexpected EOF on DERP relay")).toBe(true);
    expect(isTransientSendError("permission denied")).toBe(false);
    expect(isTransientSendError("no such file or directory")).toBe(false);
    expect(isTransientSendError("insufficient disk space")).toBe(false);
    expect(isTransientSendError("Source file modified during transfer")).toBe(false);
    expect(isTransientSendError("boom")).toBe(false);
  });

  it("persists filePath/peerId on outbound sends and safely sanitizes reloaded localStorage rows", async () => {
    const settingsRef = { current: makeSettings() };
    const onSendErrorRef = { current: vi.fn() };
    const incomingBridgeRef = { current: null };

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") return Promise.reject(new Error("permission denied"));
      return Promise.resolve(undefined);
    });

    const { result, unmount } = renderHook(() =>
      useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef,
      }),
    );

    await act(async () => {
      await result.current.sendFile(makePeer(), ["/Users/me/report.pdf"]);
    });
    expect(result.current.transfers).toHaveLength(1);
    const failed = result.current.transfers[0];
    expect(failed.status).toBe("error");
    expect(failed.filePath).toBe("/Users/me/report.pdf");
    expect(failed.peerId).toBe("peer-studio");
    expect(failed.peerMachineName).toBe("studio-mac");

    act(() => {
      result.current.flushTransferPersistence();
    });
    unmount();

    // Corrupt optional fields on a second stored record to verify sanitization.
    const parsed = JSON.parse(storageMap["taildrop-transfers"]) as { v: number; data: unknown[] };
    parsed.data.push({
      id: "corrupt-opt",
      filename: "bad.bin",
      peerName: "Mac",
      direction: "sent",
      timestamp: 1000,
      status: "error",
      filePath: 12345,
      peerId: { bad: true },
      bytesSent: -10,
    });
    storageMap["taildrop-transfers"] = JSON.stringify(parsed);

    const reloaded = renderHook(() =>
      useTransfers({
        settingsRef: settingsRef as never,
        onSendErrorRef: onSendErrorRef as never,
        incomingBridgeRef,
      }),
    );
    const reloadedFailed = reloaded.result.current.transfers.find((t) => t.id === failed.id);
    expect(reloadedFailed?.filePath).toBe("/Users/me/report.pdf");
    expect(reloadedFailed?.peerId).toBe("peer-studio");

    const sanitizedCorrupt = reloaded.result.current.transfers.find((t) => t.id === "corrupt-opt");
    expect(sanitizedCorrupt).toBeDefined();
    expect(sanitizedCorrupt?.filePath).toBeUndefined();
    expect(sanitizedCorrupt?.peerId).toBeUndefined();
    expect(sanitizedCorrupt?.bytesSent).toBeUndefined();
  });

  it("listens to real send-progress events and suppresses legacy simulated transfer-progress jumps", async () => {
    const gate = deferred<void>();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") return gate.promise;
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

    let sendPromise!: Promise<void>;
    act(() => {
      sendPromise = result.current.sendFile(makePeer(), ["/tmp/movie.mkv"]);
    });
    await act(async () => {
      await Promise.resolve();
    });

    const id = result.current.transfers[0].id;
    act(() => {
      emitEvent("send-progress", {
        transferId: id,
        bytesSent: 50 * 1024 * 1024,
        totalBytes: 200 * 1024 * 1024,
        progress: 25,
      });
    });
    expect(result.current.transfers[0].progress).toBe(25);
    expect(result.current.transfers[0].bytesSent).toBe(50 * 1024 * 1024);
    expect(result.current.transfers[0].totalBytes).toBe(200 * 1024 * 1024);

    // Subsequent legacy simulated 90% jump MUST NOT clobber real byte progress!
    act(() => {
      emitEvent("transfer-progress", { transferId: id, progress: 90 });
    });
    expect(result.current.transfers[0].progress).toBe(25);

    await act(async () => {
      gate.resolve();
      await sendPromise;
    });
    expect(result.current.transfers[0].status).toBe("success");
    expect(result.current.transfers[0].progress).toBe(100);
  });

  it("auto-retries transient send errors up to 3 attempts with backoff and succeeds when peer recovers", async () => {
    vi.useFakeTimers();
    let attempts = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") {
        attempts += 1;
        if (attempts < 3) {
          return Promise.reject(new Error("connection reset by peer"));
        }
        return Promise.resolve("ok");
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

    let sendPromise!: Promise<void>;
    act(() => {
      sendPromise = result.current.sendFile(makePeer(), ["/tmp/backup.tar"]);
    });

    // Advance past both jittered retry delays (max ~1.8s + ~4.8s = ~6.6s)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
      await sendPromise;
    });

    expect(attempts).toBe(MAX_SEND_ATTEMPTS);
    expect(result.current.transfers[0].status).toBe("success");
    expect(onSendErrorRef.current).not.toHaveBeenCalled();
  });

  it("marks failed after exhausting 3 transient attempts, and retrySend succeeds on manual retry", async () => {
    vi.useFakeTimers();
    let fail = true;
    let sendCalls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") {
        sendCalls += 1;
        if (fail) return Promise.reject(new Error("request timed out"));
        return Promise.resolve("ok");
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

    let sendPromise!: Promise<void>;
    act(() => {
      sendPromise = result.current.sendFile(makePeer(), ["/tmp/archive.zip"]);
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(12_000);
      await sendPromise;
    });

    expect(sendCalls).toBe(3);
    expect(result.current.transfers[0].status).toBe("error");
    expect(onSendErrorRef.current).toHaveBeenCalledTimes(1);

    // One-click retrySend uses persisted filePath & peerId and succeeds!
    fail = false;
    const failedId = result.current.transfers[0].id;
    await act(async () => {
      await result.current.retrySend(failedId);
    });
    expect(sendCalls).toBe(4);
    expect(result.current.transfers[0].status).toBe("success");
    expect(invokeMock).toHaveBeenLastCalledWith("send_file", {
      transferId: failedId,
      peerId: "peer-studio",
      peerName: "studio-mac",
      filePath: "/tmp/archive.zip",
    });
  });

  it("cancelSend cancels active and backoff-sleeping sends, invokes cancel_send, and ignores unsupported errors", async () => {
    vi.useFakeTimers();
    let calls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") {
        calls += 1;
        return Promise.reject(new Error("network timeout"));
      }
      if (cmd === "cancel_send") {
        return Promise.reject(new Error("Command cancel_send not found"));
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

    let sendPromise!: Promise<void>;
    act(() => {
      sendPromise = result.current.sendFile(makePeer(), ["/tmp/large.iso"]);
    });

    // Let attempt 1 fail and enter backoff sleep (status remains "sending", attempt = 2).
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(calls).toBe(1);
    const id = result.current.transfers[0].id;
    expect(result.current.transfers[0].status).toBe("sending");
    expect(result.current.transfers[0].attempt).toBe(2);

    // Cancel during backoff sleep -> wakes immediately, marks cancelled, never runs attempt 2!
    await act(async () => {
      await result.current.cancelSend(id);
      await sendPromise;
    });

    expect(invokeMock).toHaveBeenCalledWith("cancel_send", { transferId: id });
    expect(calls).toBe(1);
    expect(result.current.transfers[0].status).toBe("cancelled");
    expect(onSendErrorRef.current).not.toHaveBeenCalled();

    // Cancelled send can also be retried via retrySend!
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "send_file" ? Promise.resolve("ok") : Promise.resolve(undefined),
    );
    await act(async () => {
      await result.current.retrySend(id);
    });
    expect(result.current.transfers[0].status).toBe("success");
  });

  it("ignores retrySend for received or incomplete legacy records", async () => {
    const legacy: TransferRecord = {
      id: "legacy-1",
      filename: "old.txt",
      peerName: "Mac",
      direction: "sent",
      timestamp: 1000,
      status: "error",
    };
    storageMap["taildrop-transfers"] = JSON.stringify({ v: 1, data: [legacy] });

    const { result } = renderHook(() =>
      useTransfers({
        settingsRef: { current: makeSettings() } as never,
        onSendErrorRef: { current: undefined } as never,
        incomingBridgeRef: { current: null },
      }),
    );

    await act(async () => {
      await result.current.retrySend("legacy-1");
    });
    expect(invokeMock).not.toHaveBeenCalledWith("send_file", expect.anything());
  });

  it("superseded send_file settling after cancelSend -> immediate retrySend cannot clobber the active retry", async () => {
    const firstGate = deferred<string>();
    const secondGate = deferred<string>();
    const thirdGate = deferred<string>();
    const fourthGate = deferred<string>();
    let callNum = 0;

    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "send_file") {
        callNum += 1;
        if (callNum === 1) return firstGate.promise;
        if (callNum === 2) return secondGate.promise;
        if (callNum === 3) return thirdGate.promise;
        return fourthGate.promise;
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

    // Case A: superseded run REJECTS after cancelSend -> immediate retrySend
    let firstSend!: Promise<void>;
    act(() => {
      firstSend = result.current.sendFile(makePeer(), ["/tmp/race-reject.bin"]);
    });
    await act(async () => {
      await Promise.resolve();
    });
    const idA = result.current.transfers[0].id;
    expect(callNum).toBe(1);

    // Cancel while firstGate is still pending, then immediately retry before firstGate settles.
    let retryA!: Promise<void>;
    await act(async () => {
      await result.current.cancelSend(idA);
      retryA = result.current.retrySend(idA);
      await Promise.resolve();
    });
    expect(callNum).toBe(2);
    expect(result.current.transfers.find((t) => t.id === idA)?.status).toBe("sending");

    // Superseded firstGate rejects with a permanent error -> MUST NOT overwrite retryA or fire onSendError!
    await act(async () => {
      firstGate.reject(new Error("permission denied"));
      await firstSend;
      await Promise.resolve();
    });
    expect(result.current.transfers.find((t) => t.id === idA)?.status).toBe("sending");
    expect(result.current.transfers.find((t) => t.id === idA)?.error).toBeUndefined();
    expect(onSendErrorRef.current).not.toHaveBeenCalled();

    // Retry A resolves cleanly.
    await act(async () => {
      secondGate.resolve("ok");
      await retryA;
    });
    expect(result.current.transfers.find((t) => t.id === idA)?.status).toBe("success");

    // Case B: superseded run RESOLVES after cancelSend -> immediate retrySend
    let thirdSend!: Promise<void>;
    act(() => {
      thirdSend = result.current.sendFile(makePeer(), ["/tmp/race-resolve.bin"]);
    });
    await act(async () => {
      await Promise.resolve();
    });
    const idB = result.current.transfers[0].id;
    expect(callNum).toBe(3);

    let retryB!: Promise<void>;
    await act(async () => {
      await result.current.cancelSend(idB);
      retryB = result.current.retrySend(idB);
      await Promise.resolve();
    });
    expect(callNum).toBe(4);
    expect(result.current.transfers.find((t) => t.id === idB)?.status).toBe("sending");

    // Superseded thirdGate resolves -> MUST NOT prematurely mark retryB as success!
    await act(async () => {
      thirdGate.resolve("stale ok");
      await thirdSend;
      await Promise.resolve();
    });
    expect(result.current.transfers.find((t) => t.id === idB)?.status).toBe("sending");

    // Only when fourthGate resolves does retryB settle to success.
    await act(async () => {
      fourthGate.resolve("fresh ok");
      await retryB;
    });
    expect(result.current.transfers.find((t) => t.id === idB)?.status).toBe("success");
    expect(onSendErrorRef.current).not.toHaveBeenCalled();
  });
});
