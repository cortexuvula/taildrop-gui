// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { useRef } from "react";
import type { AppSettings, IncomingFile } from "../../types";
import { isIncomingFile } from "../../lib/guards";

const invokeMock = vi.fn();
const listenCallbacks = new Map<string, (ev: { payload: unknown }) => void>();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, cb: (ev: { payload: unknown }) => void) => {
    listenCallbacks.set(event, cb);
    return () => {
      listenCallbacks.delete(event);
    };
  }),
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onFocusChanged: vi.fn(async () => () => {}),
  }),
}));
vi.mock("@tauri-apps/plugin-notification", () => ({
  isPermissionGranted: vi.fn(async () => false),
  requestPermission: vi.fn(async () => "denied"),
  sendNotification: vi.fn(),
}));

import { useIncomingFiles } from "../useIncomingFiles";
import { useTransfers } from "../useTransfers";

const baseSettings: AppSettings = {
  hiddenNodes: [],
  saveDirectory: "/Users/test/Downloads",
  autoAccept: false,
  showOfflineNodes: true,
  showExitNodes: true,
  notifications: false,
};

describe("Holistic U1 (#4): landingId round-trip for CLI-drained vs daemon-listed arrivals", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    listenCallbacks.clear();
    const store = new Map<string, string>();
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: {
        getItem: (k: string) => store.get(k) ?? null,
        setItem: (k: string, v: string) => { store.set(k, String(v)); },
        removeItem: (k: string) => { store.delete(k); },
        clear: () => { store.clear(); },
      },
    });
  });

  it("validates optional string landingId in isIncomingFile", () => {
    expect(isIncomingFile({ name: "b.txt", size: 10, landingId: "land-1" })).toBe(true);
    expect(isIncomingFile({ name: "b.txt", size: 10, landingId: 123 })).toBe(false);
  });

  it("retains incoming files with the null peerName serialized by Rust", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "get_incoming_files") return [];
      return null;
    });
    const { result, unmount } = renderHook(() => {
      const settingsRef = useRef(baseSettings);
      return useIncomingFiles({
        settings: baseSettings, settingsRef, hydrated: true, appendTransfers: () => {},
      });
    });
    await act(async () => { await Promise.resolve(); });
    const payload = [{ name: "unknown-sender.txt", size: 7, peerName: null, landingId: "land-null" }];
    expect(isIncomingFile(payload[0])).toBe(true);
    await act(async () => { listenCallbacks.get("incoming-files-changed")!({ payload }); });
    expect(result.current.incomingFiles).toEqual(payload);
    expect(result.current.bridgeRef.current.peerNameFor("unknown-sender.txt")).toBeUndefined();
    expect(result.current.bridgeRef.current.landingIdFor?.("unknown-sender.txt")).toBe("land-null");
    unmount();
  });

  it("forwards landingId on manual accept and distinguishes fresh same-name daemon arrival", async () => {
    const acceptCalls: Array<Record<string, unknown>> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "set_receive_settings") return null;
      if (cmd === "get_incoming_files") return [];
      if (cmd === "accept_file") {
        acceptCalls.push(args ?? {});
        return `/Users/test/Downloads/${String(args?.name ?? "file")}`;
      }
      return null;
    });

    const { result } = renderHook(() => {
      const settingsRef = useRef(baseSettings);
      const inc = useIncomingFiles({
        settings: baseSettings,
        settingsRef,
        hydrated: true,
        appendTransfers: () => {},
      });
      const onSendErrorRef = useRef(undefined);
      const tx = useTransfers({
        settingsRef,
        incomingBridgeRef: inc.bridgeRef,
        onSendErrorRef,
      });
      return { inc, tx };
    });

    await act(async () => {
      await Promise.resolve();
    });

    const onChanged = listenCallbacks.get("incoming-files-changed");
    expect(onChanged).toBeDefined();

    // 1. CLI-drained item with explicit landingId arrives and is manually accepted.
    const drained: IncomingFile = { name: "b.txt", size: 42, landingId: "land-abc123" };
    await act(async () => {
      onChanged!({ payload: [drained] });
    });
    expect(result.current.inc.incomingFiles).toHaveLength(1);

    await act(async () => {
      await result.current.tx.acceptFile("b.txt");
    });

    expect(acceptCalls).toHaveLength(1);
    expect(acceptCalls[0].name).toBe("b.txt");
    expect(acceptCalls[0].landingId).toBe("land-abc123");

    // 2. Immediately afterwards, a fresh daemon-listed item with the SAME name & size
    // (no landingId) arrives. It must NOT be suppressed and must invoke accept_file
    // without the stale landingId.
    const freshDaemon: IncomingFile = { name: "b.txt", size: 42 };
    await act(async () => {
      onChanged!({ payload: [freshDaemon] });
    });
    expect(result.current.inc.incomingFiles).toHaveLength(1);
    expect(result.current.inc.incomingFiles[0].landingId).toBeUndefined();

    await act(async () => {
      await result.current.tx.acceptFile("b.txt");
    });

    expect(acceptCalls).toHaveLength(2);
    expect(acceptCalls[1].name).toBe("b.txt");
    expect(acceptCalls[1].landingId).toBeUndefined();
  });

  it("forwards landingId on auto-accept", async () => {
    const acceptCalls: Array<Record<string, unknown>> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "set_receive_settings") return null;
      if (cmd === "get_incoming_files") return [];
      if (cmd === "accept_file") {
        acceptCalls.push(args ?? {});
        return `/Users/test/Downloads/${String(args?.name ?? "file")}`;
      }
      return null;
    });

    const autoSettings: AppSettings = { ...baseSettings, autoAccept: true };
    renderHook(() => {
      const settingsRef = useRef(autoSettings);
      return useIncomingFiles({
        settings: autoSettings,
        settingsRef,
        hydrated: true,
        appendTransfers: () => {},
      });
    });

    await act(async () => {
      await Promise.resolve();
    });

    const onChanged = listenCallbacks.get("incoming-files-changed");
    await act(async () => {
      onChanged!({ payload: [{ name: "auto.txt", size: 7, landingId: "land-auto-9" }] });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(acceptCalls).toHaveLength(1);
    expect(acceptCalls[0].name).toBe("auto.txt");
    expect(acceptCalls[0].landingId).toBe("land-auto-9");
  });
});
