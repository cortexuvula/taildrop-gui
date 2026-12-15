// @vitest-environment jsdom
/**
 * App tab-switching persistence:
 * - Lazy initial mount: Files view (TwoPaneView) does not mount until visited.
 * - Switching Files → Send → Files keeps TwoPaneView mounted (hidden while on
 *   Send), preserving pane path/filter/sort without re-listing or re-probing.
 * - Keyboard shortcuts inside TwoPaneView do not fire while on the Send tab.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, within, cleanup } from "@testing-library/react";

const mockInvoke = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...a: unknown[]) => mockInvoke(...a) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));
vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({ onDragDropEvent: async () => () => {} }),
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onFocusChanged: async () => () => {} }),
}));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: async () => null }));
vi.mock("@tauri-apps/plugin-process", () => ({ relaunch: async () => {} }));
vi.mock("@tauri-apps/plugin-notification", () => ({
  isPermissionGranted: async () => false,
  requestPermission: async () => "denied",
  sendNotification: () => {},
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: async () => null }));
vi.mock("@tauri-apps/plugin-autostart", () => ({
  enable: async () => {},
  disable: async () => {},
  isEnabled: async () => false,
}));

import AppWithToast from "../../App";
import { DEFAULT_SETTINGS } from "../../hooks/useSettings";

let localStorageStore: Record<string, string> = {};

function listing(path: string, names: Array<[string, "file" | "dir"]>) {
  return {
    path,
    entries: names.map(([name, type], i) => ({
      name,
      type,
      link: false,
      size: 10 + i,
      mtime: 1700000000,
      perm: 420,
    })),
    skipped: 0,
    user: "",
    home: "/",
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  localStorageStore = {
    "taildrop-settings": JSON.stringify({
      ...DEFAULT_SETTINGS,
      saveDirectory: "/Users/me/Downloads",
    }),
  };
  vi.stubGlobal("localStorage", {
    getItem: (k: string) => localStorageStore[k] ?? null,
    setItem: (k: string, v: string) => { localStorageStore[k] = v; },
    removeItem: (k: string) => { delete localStorageStore[k]; },
  });
  Element.prototype.scrollIntoView = vi.fn();

  mockInvoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "get_tailscale_status":
        return [{
          id: "self", public_key: "pk", hostname: "this-machine",
          dns_name: "this-machine.tail.ts.net.", display_name: "This Machine",
          machine_name: "this-machine", os: "macos", ips: ["100.64.0.1"],
          online: true, is_self: true, is_exit_node: false,
        }];
      case "get_recent_receipts":
        return { receipts: [], nextSinceSeq: 0, hasMore: false, reset: false };
      case "staging_recovery_scan":
        return { dirs: [] };
      case "get_incoming_files":
        return [];
      case "get_default_download_dir":
        return "/Users/me/Downloads";
      case "browser_peers":
        return [];
      case "browser_config":
        return { hosts: {}, last: "" };
      case "browser_copy_jobs":
        return [];
      case "browser_ls":
        if (args?.path === "/sub") {
          return listing("/sub", [["inside.txt", "file"]]);
        }
        return listing("/", [["sub", "dir"], ["root.txt", "file"]]);
      default:
        return null;
    }
  });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function invokeCount(cmd: string) {
  return mockInvoke.mock.calls.filter((c) => c[0] === cmd).length;
}

describe("App Send/Files tab switching", () => {
  it("mounts TwoPaneView lazily and preserves its state across Files → Send → Files", async () => {
    render(<AppWithToast />);

    // Lazy initial mount: Files view is not in the DOM and never queried yet.
    expect(screen.queryByTestId("browser-view")).toBeNull();
    expect(invokeCount("browser_ls")).toBe(0);
    expect(invokeCount("browser_peers")).toBe(0);

    // Switch to Files: TwoPaneView mounts and loads both panes.
    fireEvent.click(screen.getByRole("tab", { name: "Files" }));
    const browserView = await screen.findByTestId("browser-view");
    expect(browserView.hasAttribute("hidden")).toBe(false);
    await within(screen.getByTestId("pane-left")).findByText("root.txt");

    // Navigate left pane into /sub.
    const leftList = screen.getByTestId("pane-left").querySelector(".pane-list") as HTMLElement;
    leftList.focus();
    fireEvent.keyDown(leftList, { key: "Enter" });
    await within(screen.getByTestId("pane-left")).findByText("inside.txt");
    expect(within(screen.getByTestId("pane-left")).getByText("/sub")).toBeTruthy();

    const lsCountAfterNav = invokeCount("browser_ls");
    const peersCountAfterNav = invokeCount("browser_peers");

    // Switch back to Send: TwoPaneView stays mounted but hidden.
    fireEvent.click(screen.getByRole("tab", { name: "Send" }));
    expect(screen.getByText(/Drop files here to send via Taildrop/i)).toBeTruthy();
    expect(screen.getByTestId("browser-view").hasAttribute("hidden")).toBe(true);

    // Keyboard shortcuts on the hidden browser view must not fire.
    fireEvent.keyDown(screen.getByTestId("browser-view"), { key: "?" });
    fireEvent.keyDown(screen.getByTestId("browser-view"), { key: "n" });
    expect(screen.queryByRole("dialog")).toBeNull();

    // Switch back to Files: state (/sub) is preserved with zero new reloads.
    fireEvent.click(screen.getByRole("tab", { name: "Files" }));
    expect(screen.getByTestId("browser-view").hasAttribute("hidden")).toBe(false);
    expect(within(screen.getByTestId("pane-left")).getByText("inside.txt")).toBeTruthy();
    expect(within(screen.getByTestId("pane-left")).getByText("/sub")).toBeTruthy();
    expect(invokeCount("browser_ls")).toBe(lsCountAfterNav);
    expect(invokeCount("browser_peers")).toBe(peersCountAfterNav);
  });
});
