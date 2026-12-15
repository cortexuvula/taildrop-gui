// @vitest-environment jsdom
/**
 * Targeted regression tests for TwoPaneView:
 * 1. Destination pane auto-refreshes when an active copy job finishes (done,
 *    or partial failure), without spurious reloads for mount-time already-done
 *    jobs or preflight `exists` collisions.
 * 2. Status auto-clear timer is cleared on unmount (no leaked timer).
 * 3. Keyboard shortcuts do not fire while TwoPaneView is hidden.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, within, cleanup, act } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { TwoPaneView } from "../TwoPaneView";
import type { CopyEvent, CopyJobSnapshot } from "../../../types/browser";

const mockInvoke = vi.mocked(invoke);
const mockListen = vi.mocked(listen);

const peer1 = {
  host: "peer1",
  name: "peer-one",
  dns: "peer-one.tail.ts.net.",
  ip: "100.1.2.3",
  os: "linux",
  online: true,
  user: "",
  tailscaleSsh: true,
  browsable: true,
  isSelf: false,
};

const seedPeer1 = {
  id: "node1",
  hostname: "peer-one",
  dns_name: "peer-one.tail.ts.net",
  ips: ["100.1.2.3"],
};

let copyEventCb: ((ev: { payload: unknown }) => void) | null = null;
let mockJobs: CopyJobSnapshot[] = [];
let peer1Entries = ["existing.txt"];

function listing(path: string, names: string[], user = "", home = "/") {
  return {
    path,
    entries: names.map((name, i) => ({
      name,
      type: "file",
      link: false,
      size: 10 + i,
      mtime: 1700000000,
      perm: 420,
    })),
    skipped: 0,
    user,
    home,
  };
}

function makeJob(overrides: Partial<CopyJobSnapshot> = {}): CopyJobSnapshot {
  return {
    id: 1,
    state: "running",
    label: "a.txt → /home/u @ peer1",
    pct: 50,
    rate: "2 MB/s",
    file: "a.txt",
    skipped: 0,
    request: {
      srcTarget: "local",
      srcUser: null,
      srcDir: "/",
      dstTarget: "peer1",
      dstUser: "u",
      dstDir: "/home/u",
      names: ["a.txt"],
      replace: false,
    },
    created: 1,
    ...overrides,
  };
}

function lsCallsFor(target: string, path?: string) {
  return mockInvoke.mock.calls.filter(([cmd, args]) => {
    if (cmd !== "browser_ls") return false;
    const a = args as { target?: string; path?: string } | undefined;
    if (a?.target !== target) return false;
    return path === undefined || a?.path === path;
  });
}

function emitCopy(payload: CopyEvent) {
  expect(copyEventCb).not.toBeNull();
  act(() => {
    copyEventCb!({ payload });
  });
}

beforeEach(() => {
  mockInvoke.mockReset();
  mockListen.mockReset();
  copyEventCb = null;
  mockJobs = [];
  peer1Entries = ["existing.txt"];
  Element.prototype.scrollIntoView = vi.fn();

  mockListen.mockImplementation((async (event: string, cb: unknown) => {
    if (event === "browser-copy-event") {
      copyEventCb = cb as (ev: { payload: unknown }) => void;
    }
    return () => {};
  }) as unknown as typeof listen);

  mockInvoke.mockImplementation((async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "browser_peers":
        return [peer1];
      case "browser_config":
        return { hosts: {}, last: "" };
      case "browser_ls":
        if (args?.target === "peer1") {
          return listing("/home/u", peer1Entries, "u", "/home/u");
        }
        return listing("/", ["a.txt", "b.txt"], "", "/");
      case "browser_copy_jobs":
        return mockJobs.map((j) => ({ ...j }));
      case "browser_copy":
        return 99;
      default:
        return null;
    }
  }) as unknown as typeof invoke);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("TwoPaneView copy-finish auto-refresh", () => {
  it("refreshes the matching destination pane when a running copy transitions to done", async () => {
    mockJobs = [makeJob({ id: 1, state: "running" })];
    render(<TwoPaneView seedPeer={seedPeer1} />);

    await within(screen.getByTestId("pane-right")).findByText("existing.txt");
    await screen.findByTestId("queue-row-1");
    const peerLsBefore = lsCallsFor("peer1").length;
    const localLsBefore = lsCallsFor("local").length;

    // Job finishes and the file now exists on peer1.
    peer1Entries = ["existing.txt", "a.txt"];
    mockJobs = [makeJob({ id: 1, state: "done", pct: 100 })];
    emitCopy({ jobId: 1, event: "done", ok: true, skipped: 0 });

    await within(screen.getByTestId("pane-right")).findByText("a.txt");
    expect(lsCallsFor("peer1").length).toBe(peerLsBefore + 1);
    // Source pane (local) did not match destination and must not reload.
    expect(lsCallsFor("local").length).toBe(localLsBefore);
  });

  it("does not trigger spurious reloads for jobs already done at mount time", async () => {
    mockJobs = [makeJob({ id: 10, state: "done", pct: 100 })];
    render(<TwoPaneView seedPeer={seedPeer1} />);

    await within(screen.getByTestId("pane-right")).findByText("existing.txt");
    await screen.findByTestId("queue-row-10");
    // Give effects a tick to settle.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // Only the initial seed load for peer1 ran — no extra refresh from mount-time done job.
    expect(lsCallsFor("peer1")).toHaveLength(1);
  });

  it("refreshes on non-exists failure (partial writes) but skips preflight exists collisions", async () => {
    mockJobs = [makeJob({ id: 2, state: "running" })];
    render(<TwoPaneView seedPeer={seedPeer1} />);
    await within(screen.getByTestId("pane-right")).findByText("existing.txt");
    await screen.findByTestId("queue-row-2");
    const peerLsBefore = lsCallsFor("peer1").length;

    // Preflight `exists` failure: nothing was written, no refresh needed.
    mockJobs = [makeJob({ id: 2, state: "failed", kind: "exists", error: "already exists" })];
    emitCopy({ jobId: 2, event: "done", ok: false, kind: "exists", error: "already exists" });
    await waitFor(() =>
      expect(screen.getByTestId("queue-row-2").getAttribute("data-state")).toBe("failed"),
    );
    expect(lsCallsFor("peer1").length).toBe(peerLsBefore);

    // Next job fails mid-transfer (non-exists): destination pane refreshes.
    mockJobs = [
      ...mockJobs,
      makeJob({ id: 3, state: "running" }),
    ];
    emitCopy({ jobId: 3, event: "start" });
    await screen.findByTestId("queue-row-3");

    peer1Entries = ["existing.txt", "partial.txt"];
    mockJobs = [
      mockJobs[0],
      makeJob({ id: 3, state: "failed", kind: "denied", error: "permission denied" }),
    ];
    emitCopy({ jobId: 3, event: "done", ok: false, kind: "denied", error: "permission denied" });

    await within(screen.getByTestId("pane-right")).findByText("partial.txt");
    expect(lsCallsFor("peer1").length).toBe(peerLsBefore + 1);
  });

  it("refreshes even when a copy started via copyFrom finishes before resync returns", async () => {
    render(<TwoPaneView seedPeer={seedPeer1} />);
    await within(screen.getByTestId("pane-right")).findByText("existing.txt");
    const peerLsBefore = lsCallsFor("peer1").length;

    // Simulate an instant copy that is already `done` when `startCopy` calls resync().
    mockInvoke.mockImplementation((async (cmd: string, args?: Record<string, unknown>) => {
      switch (cmd) {
        case "browser_peers":
          return [peer1];
        case "browser_config":
          return { hosts: {}, last: "" };
        case "browser_ls":
          if (args?.target === "peer1") {
            return listing("/home/u", peer1Entries, "u", "/home/u");
          }
          return listing("/", ["a.txt", "b.txt"], "", "/");
        case "browser_copy":
          peer1Entries = ["existing.txt", "a.txt"];
          mockJobs = [makeJob({ id: 99, state: "done", pct: 100 })];
          return 99;
        case "browser_copy_jobs":
          return mockJobs.map((j) => ({ ...j }));
        default:
          return null;
      }
    }) as unknown as typeof invoke);

    const leftList = screen.getByTestId("pane-left").querySelector(".pane-list") as HTMLElement;
    fireEvent.mouseDown(screen.getByTestId("pane-left"));
    fireEvent.click(within(screen.getByTestId("pane-left")).getByText("a.txt"));
    fireEvent.keyDown(leftList, { key: "c" });

    await within(screen.getByTestId("pane-right")).findByText("a.txt");
    expect(lsCallsFor("peer1").length).toBe(peerLsBefore + 1);
  });
});

describe("TwoPaneView timer cleanup & hidden keyboard guard", () => {
  it("clears the pending status auto-clear timer on unmount", async () => {
    const clearSpy = vi.spyOn(window, "clearTimeout");
    const view = render(<TwoPaneView seedPeer={null} />);
    await screen.findAllByText("a.txt");

    // Copying same folder triggers a status notice with a 6s auto-clear timeout.
    const leftList = screen.getByTestId("pane-left").querySelector(".pane-list") as HTMLElement;
    fireEvent.mouseDown(screen.getByTestId("pane-left"));
    leftList.focus();
    fireEvent.keyDown(leftList, { key: "c" });
    await waitFor(() =>
      expect(screen.getByRole("status").textContent).toMatch(/same folder/i),
    );

    clearSpy.mockClear();
    view.unmount();
    expect(clearSpy).toHaveBeenCalledTimes(1);
  });

  it("ignores keyboard shortcuts while hidden", async () => {
    const view = render(<TwoPaneView seedPeer={null} />);
    await screen.findAllByText("a.txt");

    view.rerender(<TwoPaneView hidden seedPeer={null} />);
    const root = screen.getByTestId("browser-view");
    expect(root.hasAttribute("hidden")).toBe(true);

    fireEvent.keyDown(root, { key: "?" });
    fireEvent.keyDown(root, { key: "n" });
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
