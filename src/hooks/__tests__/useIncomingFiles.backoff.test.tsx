// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import {
  useIncomingFiles,
  isTransientAutoAcceptError,
  AUTO_ACCEPT_RETRY_DELAYS_MS,
} from "../useIncomingFiles";
import { DEFAULT_SETTINGS } from "../useSettings";
import type { AppSettings, IncomingFile } from "../../types";

const invokeMock = vi.hoisted(() => vi.fn());
const listeners = vi.hoisted(
  () => ({}) as Record<string, (e: { payload: unknown }) => void>,
);

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
    listeners[event] = handler;
    return () => {};
  },
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onFocusChanged: async () => () => {},
  }),
}));
vi.mock("@tauri-apps/plugin-notification", () => ({
  isPermissionGranted: async () => true,
  requestPermission: async () => "granted",
  sendNotification: vi.fn(),
}));

function makeSettings(overrides: Partial<AppSettings> = {}): AppSettings {
  return { ...DEFAULT_SETTINGS, saveDirectory: "/tmp/save", ...overrides };
}

beforeEach(() => {
  invokeMock.mockReset();
  for (const k of Object.keys(listeners)) delete listeners[k];
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("useIncomingFiles smart auto-accept backoff", () => {
  it("classifies transient vs permanent auto-accept errors", () => {
    expect(isTransientAutoAcceptError("connection reset by peer")).toBe(true);
    expect(isTransientAutoAcceptError("daemon timed out")).toBe(true);
    expect(isTransientAutoAcceptError("sharing violation: file in use")).toBe(true);
    expect(isTransientAutoAcceptError("disk full")).toBe(false);
    expect(isTransientAutoAcceptError("permission denied")).toBe(false);
    expect(isTransientAutoAcceptError("Save directory does not exist")).toBe(false);
  });

  it("retries transient auto-accept errors at 5s -> 15s -> 45s (max 3 retries) while keeping the file visible", async () => {
    vi.useFakeTimers();
    const file: IncomingFile = {
      name: "dataset.tar.gz",
      size: 4096,
      peerName: "Studio",
      landingId: "lid-1",
    };
    const acceptTimes: number[] = [];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_incoming_files") return Promise.resolve([file]);
      if (cmd === "accept_file") {
        acceptTimes.push(Date.now());
        return Promise.reject(new Error("connection reset by peer"));
      }
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ autoAccept: true });
    const settingsRef = { current: settings };
    const { result } = renderHook(() =>
      useIncomingFiles({
        settings,
        settingsRef: settingsRef as never,
        hydrated: true,
        appendTransfers: () => {},
      }),
    );

    // Initial attempt fires immediately and fails transiently -> file stays visible immediately!
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10);
    });
    expect(acceptTimes).toHaveLength(1);
    expect(result.current.incomingFiles).toEqual([file]);

    // Still deferred before 5s (even if backend re-emits the same snapshot).
    act(() => {
      listeners["incoming-files-changed"]?.({ payload: [file] });
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4_900);
    });
    expect(acceptTimes).toHaveLength(1);
    expect(result.current.incomingFiles).toEqual([file]);

    // Retry #1 fires at 5s.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200);
    });
    expect(acceptTimes).toHaveLength(2);
    expect(result.current.incomingFiles).toEqual([file]);

    // Retry #2 fires 15s later (not before).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(14_800);
    });
    expect(acceptTimes).toHaveLength(2);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300);
    });
    expect(acceptTimes).toHaveLength(3);
    expect(result.current.incomingFiles).toEqual([file]);

    // Retry #3 fires 45s after retry #2 (at t=65_000, not before).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(44_500);
    });
    expect(acceptTimes).toHaveLength(3);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(600);
    });
    expect(acceptTimes).toHaveLength(1 + AUTO_ACCEPT_RETRY_DELAYS_MS.length);
    expect(acceptTimes[1] - acceptTimes[0]).toBe(5_000);
    expect(acceptTimes[2] - acceptTimes[1]).toBe(15_000);
    expect(acceptTimes[3] - acceptTimes[2]).toBe(45_000);
    expect(result.current.incomingFiles).toEqual([file]);

    // Exhausted after 3 automatic retries: no more automatic retries even after 5 minutes,
    // while file remains visible for manual retry.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300_000);
    });
    expect(acceptTimes).toHaveLength(4);
    expect(result.current.incomingFiles).toEqual([file]);
  });

  it("recovers automatically on retry #1 when the transient glitch resolves", async () => {
    vi.useFakeTimers();
    const file: IncomingFile = { name: "notes.md", size: 512, peerName: "Mac", landingId: "lid-2" };
    let attempts = 0;
    let inbox: IncomingFile[] = [file];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_incoming_files") return Promise.resolve(inbox);
      if (cmd === "accept_file") {
        attempts += 1;
        if (attempts === 1) return Promise.reject(new Error("daemon temporarily unavailable"));
        inbox = [];
        return Promise.resolve("/tmp/save/notes.md");
      }
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ autoAccept: true });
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
    expect(attempts).toBe(1);
    expect(result.current.incomingFiles).toEqual([file]);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_100);
    });
    expect(attempts).toBe(2);
    expect(result.current.incomingFiles).toEqual([]);
  });

  it("allows immediate manual accept during backoff and cancels pending automatic retry", async () => {
    vi.useFakeTimers();
    const file: IncomingFile = { name: "manual.bin", size: 128, peerName: "Mac", landingId: "lid-3" };
    let acceptCalls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "get_incoming_files") return Promise.resolve([file]);
      if (cmd === "accept_file") {
        acceptCalls += 1;
        return Promise.reject(new Error("request timed out"));
      }
      return Promise.resolve(undefined);
    });

    const settings = makeSettings({ autoAccept: true });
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
    expect(acceptCalls).toBe(1);
    expect(result.current.incomingFiles).toEqual([file]);

    // User manually clicks Accept at t=1s (well before the 5s auto-retry).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
      const saved = await result.current.bridgeRef.current.runAccept("manual.bin", () =>
        Promise.resolve("/tmp/save/manual.bin"),
      );
      expect(saved).toBe("/tmp/save/manual.bin");
    });
    expect(result.current.incomingFiles).toEqual([]);

    // Advancing past 5s must NOT trigger an automatic retry after manual success.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(acceptCalls).toBe(1);
  });
});
