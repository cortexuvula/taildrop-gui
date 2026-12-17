// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { usePeers } from "../usePeers";
import { DEFAULT_SETTINGS } from "../useSettings";
import type { AppSettings, Peer } from "../../types";

const invokeMock = vi.hoisted(() => vi.fn());
const focusHandlers = vi.hoisted(
  () => [] as Array<(e: { payload: boolean }) => void>,
);

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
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

function makePeer(overrides: Partial<Peer> = {}): Peer {
  return {
    id: "peer-1",
    public_key: "nodekey:1",
    hostname: "host",
    display_name: "Host",
    machine_name: "host",
    dns_name: "host.corp.ts.net.",
    os: "linux",
    online: true,
    is_self: false,
    is_exit_node: false,
    ips: ["100.64.0.1"],
    ...overrides,
  };
}

function makeSettings(overrides: Partial<AppSettings> = {}): AppSettings {
  return { ...DEFAULT_SETTINGS, ...overrides };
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

beforeEach(() => {
  invokeMock.mockReset();
  focusHandlers.length = 0;
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("Audit #66b: usePeers tailnet domain boundary and superseded error guard", () => {
  it("hides external exit nodes whose tailnet shares a suffix (e.g. mycorp.ts.net vs corp.ts.net)", async () => {
    const peers: Peer[] = [
      makePeer({
        id: "self",
        dns_name: "laptop.corp.ts.net.",
        is_self: true,
      }),
      makePeer({
        id: "own-exit",
        dns_name: "router.corp.ts.net.",
        is_exit_node: true,
      }),
      makePeer({
        id: "suffix-collision-exit",
        dns_name: "exit.mycorp.ts.net.",
        is_exit_node: true,
      }),
      makePeer({
        id: "mullvad-exit",
        dns_name: "us-nyc-01.mullvad.ts.net.",
        is_exit_node: true,
      }),
      makePeer({
        id: "shared-non-exit",
        dns_name: "nas.mycorp.ts.net.",
        is_exit_node: false,
      }),
    ];

    invokeMock.mockResolvedValue(peers);

    const { result, rerender } = renderHook(
      ({ showExitNodes }: { showExitNodes: boolean }) =>
        usePeers(makeSettings({ showExitNodes })),
      { initialProps: { showExitNodes: false } },
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Own-tailnet exit node + shared non-exit peer are visible; suffix-colliding external exit node is hidden!
    expect(result.current.visiblePeers.map((p) => p.id)).toEqual([
      "own-exit",
      "shared-non-exit",
    ]);

    // Enabling showExitNodes reveals external exit nodes too.
    rerender({ showExitNodes: true });
    expect(result.current.visiblePeers.map((p) => p.id)).toEqual([
      "own-exit",
      "suffix-collision-exit",
      "mullvad-exit",
      "shared-non-exit",
    ]);
  });

  it("does not surface an error from a superseded peer request while a newer follow-up is queued", async () => {
    const call1 = deferred<Peer[]>();
    const call2 = deferred<Peer[]>();
    let calls = 0;

    invokeMock.mockImplementation(() => {
      calls += 1;
      return calls === 1 ? call1.promise : call2.promise;
    });

    const { result } = renderHook(() => usePeers(makeSettings()));

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(calls).toBe(1);

    // Focus bumps requestSeqRef (superseding call #1) and queues follow-up call #2.
    act(() => {
      for (const h of focusHandlers) h({ payload: true });
    });

    // Superseded call #1 rejects -> must NOT set error or flip loading off prematurely!
    await act(async () => {
      call1.reject(new Error("stale timeout"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.error).toBeNull();
    expect(result.current.loading).toBe(true);
    expect(calls).toBe(2);

    // Follow-up call #2 resolves cleanly.
    await act(async () => {
      call2.resolve([makePeer({ id: "p1" })]);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(result.current.error).toBeNull();
    expect(result.current.loading).toBe(false);
    expect(result.current.peers.map((p) => p.id)).toEqual(["p1"]);
  });
});
