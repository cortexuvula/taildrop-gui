// @vitest-environment jsdom
import { StrictMode, useState } from "react";
import ReactDOM, { type Root } from "react-dom/client";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, act, cleanup, within } from "@testing-library/react";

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

import AppWithToast from "../../../App";
import { TwoPaneView } from "../TwoPaneView";
import { MachinePicker } from "../MachinePicker";
import { ConfirmDialog, KnownHostsDialog, NameDialog } from "../dialogs";
import { useBrowserPane } from "../../../hooks/useBrowserPane";
import { DEFAULT_SETTINGS } from "../../../hooks/useSettings";
import type { BrowserPeer, KnownHostPin } from "../../../types/browser";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const samplePeers: BrowserPeer[] = [
  {
    host: "local",
    name: "This computer",
    dns: "",
    ip: "",
    os: "",
    online: true,
    user: "",
    tailscaleSsh: false,
    browsable: true,
    isSelf: true,
  },
  {
    host: "studio-mac",
    name: "studio-mac",
    dns: "studio-mac.ts.net.",
    ip: "100.64.0.2",
    os: "macos",
    online: true,
    user: "",
    tailscaleSsh: true,
    browsable: true,
    isSelf: false,
  },
  {
    host: "linux-box",
    name: "linux-box",
    dns: "linux-box.ts.net.",
    ip: "100.64.0.3",
    os: "linux",
    online: true,
    user: "",
    tailscaleSsh: true,
    browsable: true,
    isSelf: false,
  },
];

let localStorageStore: Record<string, string> = {};

beforeEach(() => {
  mockInvoke.mockReset();
  Element.prototype.scrollIntoView = vi.fn();
  localStorageStore = {
    "taildrop-settings": JSON.stringify({
      ...DEFAULT_SETTINGS,
      saveDirectory: "/Users/me/Downloads",
    }),
  };
  vi.stubGlobal("localStorage", {
    getItem: (k: string) => localStorageStore[k] ?? null,
    setItem: (k: string, v: string) => {
      localStorageStore[k] = v;
    },
    removeItem: (k: string) => {
      delete localStorageStore[k];
    },
  });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("TwoPaneView list-scoped shortcuts, focusable listbox, ErrorPane retry, filter & truncation (#12, #13, #14, #39, #44, #45)", () => {
  it("scopes shortcuts to .pane-list, preserves native Enter/Space on buttons, switches panes on F6, and prunes filtered marks", async () => {
    mockInvoke.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      switch (cmd) {
        case "browser_peers":
          return samplePeers.slice(1);
        case "browser_config":
          return { hosts: {}, last: "" };
        case "browser_copy_jobs":
          return [];
        case "browser_ls":
          if (args?.target === "studio-mac") {
            throw { message: "No such folder", kind: "notfound" };
          }
          return {
            path: "/good",
            entries: [
              { name: "alpha.txt", type: "file", link: false, size: 10, mtime: 100, perm: 420 },
              { name: "beta.txt", type: "file", link: false, size: 20, mtime: 100, perm: 420 },
              { name: ".secret", type: "file", link: false, size: 5, mtime: 100, perm: 420 },
            ],
            skipped: 0,
            truncated: true,
            user: "",
            home: "/good",
          };
        default:
          return null;
      }
    });

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    const rightPane = screen.getByTestId("pane-right");
    await within(leftPane).findByText("alpha.txt");

    // 1. Focusable listbox with aria-activedescendant + partial-results banner (#13, #44).
    const leftList = leftPane.querySelector(".pane-list") as HTMLElement;
    expect(leftList.getAttribute("tabindex")).toBe("0");
    expect(leftList.getAttribute("aria-activedescendant")).toBeTruthy();
    expect(within(leftPane).getByText(/Partial results/i)).toBeTruthy();

    // 2. Pressing Enter/Space on a focused button must NOT be intercepted by list shortcuts (#12).
    const refreshBtn = within(leftPane).getByRole("button", { name: "Refresh" });
    refreshBtn.focus();
    const enterNotPrevented = fireEvent.keyDown(refreshBtn, { key: "Enter" });
    const spaceNotPrevented = fireEvent.keyDown(refreshBtn, { key: " " });
    expect(enterNotPrevented).toBe(true);
    expect(spaceNotPrevented).toBe(true);
    expect(within(leftPane).queryByText(/marked/i)).toBeNull();

    // 3. F6 switches active pane and moves focus to the other pane's .pane-list (#12, #13).
    leftList.focus();
    fireEvent.keyDown(leftList, { key: "F6" });
    expect(rightPane.getAttribute("data-active")).toBe("true");
    expect(document.activeElement).toBe(rightPane.querySelector(".pane-list"));

    // 4. Mark alpha.txt in left pane, then filter to "zzz" -> hidden mark is pruned (#45),
    //    filter chip stays after Enter, "No items match filter" displays, and Escape clears (#39).
    leftList.focus();
    fireEvent.click(within(leftPane).getByText("alpha.txt"));
    fireEvent.keyDown(leftList, { key: " " });
    expect(within(leftPane).getByText(/1 marked/i)).toBeTruthy();

    fireEvent.keyDown(leftList, { key: "/" });
    const filterInput = within(leftPane).getByLabelText("Filter names");
    fireEvent.change(filterInput, { target: { value: "zzz" } });
    fireEvent.keyDown(filterInput, { key: "Enter" });
    expect(document.activeElement).toBe(leftList);
    expect(within(leftPane).getByText("Filter: zzz")).toBeTruthy();
    expect(within(leftPane).getByText("No items match filter")).toBeTruthy();
    expect(within(leftPane).queryByText(/marked/i)).toBeNull();

    // Pressing Escape with filter input closed clears the active filter.
    fireEvent.keyDown(leftList, { key: "Escape" });
    expect(within(leftPane).queryByText("Filter: zzz")).toBeNull();
    expect(within(leftPane).getByText("alpha.txt")).toBeTruthy();

    // 5. Failed request Retry retries exact failed request, while Return to previous folder restores /good (#14).
    fireEvent.click(rightPane.querySelector(".machine-picker-button") as HTMLButtonElement);
    const menu = document.querySelector<HTMLElement>('.machine-menu[data-pane-id="right"]')!;
    fireEvent.click(within(menu).getByText("studio-mac"));
    const errorAlert = await within(rightPane).findByRole("alert");
    expect(errorAlert.textContent).toContain("studio-mac");

    const lsCallsBeforeRetry = mockInvoke.mock.calls.filter(([c]) => c === "browser_ls").length;
    fireEvent.click(within(rightPane).getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      const lsCalls = mockInvoke.mock.calls.filter(([c]) => c === "browser_ls");
      expect(lsCalls.length).toBe(lsCallsBeforeRetry + 1);
      expect(lsCalls[lsCalls.length - 1]?.[1]).toEqual({ target: "studio-mac", path: "", asUser: null });
    });

    fireEvent.click(within(rightPane).getByRole("button", { name: "Refresh" }));
    await waitFor(() => {
      const lsCalls = mockInvoke.mock.calls.filter(([c]) => c === "browser_ls");
      expect(lsCalls[lsCalls.length - 1]?.[1]).toEqual({ target: "studio-mac", path: "", asUser: null });
    });
    expect(within(rightPane).getByRole("button", { name: "Return to previous folder" })).toBeTruthy();

    fireEvent.click(within(rightPane).getByRole("button", { name: "Return to previous folder" }));
    await within(rightPane).findByText("alpha.txt");
  });

  it("advances sort key & direction cleanly in a single pure updater under StrictMode (#46)", async () => {
    mockInvoke.mockResolvedValue({
      path: "/",
      entries: [
        { name: "b.txt", type: "file", link: false, size: 1, mtime: 10, perm: 420 },
        { name: "a.txt", type: "file", link: false, size: 2, mtime: 20, perm: 420 },
      ],
      skipped: 0,
      truncated: false,
      user: "",
      home: "/",
    });

    function SortHarness() {
      const pane = useBrowserPane({ initialTarget: "local", userFor: () => null });
      return (
        <div>
          <span data-testid="sort">{`${pane.sortKey}:${pane.sortAsc ? "asc" : "desc"}`}</span>
          <button onClick={pane.cycleSort}>Cycle</button>
        </div>
      );
    }

    render(
      <StrictMode>
        <SortHarness />
      </StrictMode>,
    );

    expect(screen.getByTestId("sort").textContent).toBe("name:asc");
    fireEvent.click(screen.getByRole("button", { name: "Cycle" }));
    expect(screen.getByTestId("sort").textContent).toBe("size:asc");
    fireEvent.click(screen.getByRole("button", { name: "Cycle" }));
    expect(screen.getByTestId("sort").textContent).toBe("mtime:asc");
    fireEvent.click(screen.getByRole("button", { name: "Cycle" }));
    // Under StrictMode double-invocation, direction must flip ONCE to desc (not twice back to asc!).
    expect(screen.getByTestId("sort").textContent).toBe("name:desc");
  });
});

describe("MachinePicker portal, stable highlight & accessible listbox (#26, #40, #41)", () => {
  it("portals outside parent container, keeps highlight across parent rerenders, exposes Change user as button, and restores trigger focus", () => {
    function PickerHost() {
      const [tick, setTick] = useState(0);
      return (
        <div>
          <button onClick={() => setTick((t) => t + 1)}>Rerender {tick}</button>
          <div data-testid="clip-parent" style={{ overflow: "hidden" }}>
            <MachinePicker
              paneId="right"
              machines={[...samplePeers]}
              target="studio-mac"
              userFor={() => "alice"}
              onPick={vi.fn()}
              onChangeUser={vi.fn()}
            />
          </div>
        </div>
      );
    }

    render(<PickerHost />);
    const clipParent = screen.getByTestId("clip-parent");
    const trigger = within(clipParent).getByRole("button", { name: /studio-mac/i });
    fireEvent.click(trigger);

    // Popover is portaled into document.body, NOT inside clipParent.
    const popover = document.querySelector<HTMLElement>('.machine-popover[data-pane-id="right"]')!;
    expect(popover).toBeTruthy();
    expect(clipParent.contains(popover)).toBe(false);
    expect(document.body.contains(popover)).toBe(true);

    // Listbox receives focus with active descendant; Change user… is a separate button outside options.
    const listbox = within(popover).getByRole("listbox", { name: "Choose machine" });
    expect(document.activeElement).toBe(listbox);
    expect(listbox.getAttribute("aria-activedescendant")).toBeTruthy();
    const changeUserBtn = within(popover).getByRole("button", { name: "Change user…" });
    expect(listbox.contains(changeUserBtn)).toBe(false);

    // Move highlight to linux-box and trigger an unrelated parent rerender -> highlight stays on linux-box!
    fireEvent.keyDown(listbox, { key: "ArrowDown" });
    expect(listbox.querySelector(".machine-item.cursor")?.textContent).toContain("linux-box");
    fireEvent.click(screen.getByRole("button", { name: /Rerender 0/ }));
    expect(listbox.querySelector(".machine-item.cursor")?.textContent).toContain("linux-box");

    // Escape closes popover and restores focus to trigger.
    fireEvent.keyDown(listbox, { key: "Escape" });
    expect(document.querySelector('.machine-popover[data-pane-id="right"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });
});

describe("KnownHostsDialog per-pin busy & focus restore (#42) and Name/ConfirmDialog a11y (#43)", () => {
  it("tracks overlapping Forget requests independently and restores focus when a row disappears", async () => {
    const pins: KnownHostPin[] = [
      { host: "host-a", flavor: "openssh", fingerprint: "SHA256:aaa" },
      { host: "host-b", flavor: "openssh", fingerprint: "SHA256:bbb" },
    ];
    const forgetA = deferred<void>();
    const forgetB = deferred<void>();

    mockInvoke.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "browser_known_hosts") return Promise.resolve(pins);
      if (cmd === "browser_forget_host_key") {
        return args?.host === "host-a" ? forgetA.promise : forgetB.promise;
      }
      return Promise.resolve(null);
    });

    render(<KnownHostsDialog onClose={vi.fn()} />);
    const btnA = (await screen.findByRole("button", {
      name: /Forget the OpenSSH key for host-a/i,
    })) as HTMLButtonElement;
    const btnB = screen.getByRole("button", {
      name: /Forget the OpenSSH key for host-b/i,
    }) as HTMLButtonElement;

    // Start both overlapping Forget requests.
    btnA.focus();
    fireEvent.click(btnA);
    fireEvent.click(btnB);
    expect(btnA.disabled).toBe(true);
    expect(btnB.disabled).toBe(true);

    // Settling host-a MUST keep host-b disabled while host-b is still pending!
    await act(async () => {
      forgetA.resolve();
      await forgetA.promise;
    });
    await waitFor(() => expect(screen.queryByText("host-a")).toBeNull());
    expect(btnB.disabled).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Close" }));

    await act(async () => {
      forgetB.resolve();
      await forgetB.promise;
    });
    await waitFor(() => expect(screen.getByTestId("known-hosts-empty")).toBeTruthy());
  });

  it("explicitly labels NameDialog input and links ConfirmDialog description via aria-describedby", () => {
    const { unmount } = render(
      <NameDialog
        title='Rename "notes.txt"'
        initial="notes.txt"
        confirmLabel="Rename"
        onConfirm={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    expect(screen.getByRole("textbox", { name: 'Rename "notes.txt"' })).toBeTruthy();
    unmount();

    render(
      <ConfirmDialog
        title="Delete 1 item?"
        body="notes.txt will be permanently deleted."
        confirmLabel="Delete"
        danger
        onConfirm={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    const dlg = screen.getByRole("dialog");
    const descId = dlg.getAttribute("aria-describedby");
    expect(descId).toBeTruthy();
    expect(document.getElementById(descId!)?.textContent).toContain("permanently deleted");
  });
});

describe("App ARIA tablist keyboard navigation & tabpanel association (#17)", () => {
  it("runs the production main entry point under StrictMode with failed discovery and an empty inbox", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_tailscale_status") return [];
      if (cmd === "get_recent_receipts") return { receipts: [], nextSinceSeq: 0, hasMore: false, reset: false };
      if (cmd === "staging_recovery_scan") return { dirs: [] };
      if (cmd === "get_incoming_files") return [];
      if (cmd === "get_default_download_dir") return "/downloads";
      if (cmd === "browser_peers") throw new Error("discovery offline");
      if (cmd === "browser_config") return { hosts: {}, last: "" };
      if (cmd === "browser_copy_jobs") return [];
      if (cmd === "browser_ls") return { path: "/", home: "/", entries: [], skipped: 0, user: "" };
      return null;
    });
    const mount = document.createElement("div");
    mount.id = "root";
    document.body.append(mount);
    const create = ReactDOM.createRoot;
    let root: Root | undefined;
    vi.spyOn(ReactDOM, "createRoot").mockImplementation((...args) => {
      root = create(...args);
      return root;
    });
    try {
      await act(async () => { await import("../../../main"); });
      const send = await screen.findByRole("tab", { name: "Send" });
      fireEvent.keyDown(send, { key: "ArrowRight" });
      await screen.findByText(/Couldn't refresh machines or accounts: discovery offline/);
      expect(screen.getAllByRole("listbox")).toHaveLength(2);
      expect(mockInvoke.mock.calls.some(([cmd]) => cmd === "send_file" || cmd === "browser_copy")).toBe(false);
    } finally {
      await act(async () => root?.unmount());
      mount.remove();
    }
  });

  it("supports roving tabIndex, ArrowRight/ArrowLeft/Home/End, and linked tabpanels", async () => {
    mockInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "get_tailscale_status") return [];
      if (cmd === "get_recent_receipts") return { receipts: [], nextSinceSeq: 0, hasMore: false, reset: false };
      if (cmd === "staging_recovery_scan") return { dirs: [] };
      if (cmd === "get_incoming_files") return [];
      if (cmd === "get_default_download_dir") return "/Users/me/Downloads";
      if (cmd === "browser_peers") return [];
      if (cmd === "browser_config") return { hosts: {}, last: "" };
      if (cmd === "browser_copy_jobs") return [];
      if (cmd === "browser_ls") return { path: "/", entries: [], skipped: 0, truncated: false, user: "", home: "/" };
      return null;
    });

    render(<AppWithToast />);
    const sendTab = screen.getByRole("tab", { name: "Send" });
    const filesTab = screen.getByRole("tab", { name: "Files" });

    // Roving tab stop: only active tab has tabIndex=0.
    expect(sendTab.getAttribute("tabindex")).toBe("0");
    expect(filesTab.getAttribute("tabindex")).toBe("-1");

    const sendPanelId = sendTab.getAttribute("aria-controls");
    expect(sendPanelId).toBeTruthy();
    const sendPanel = document.getElementById(sendPanelId!);
    expect(sendPanel?.getAttribute("role")).toBe("tabpanel");
    expect(sendPanel?.getAttribute("aria-labelledby")).toBe(sendTab.id);

    // ArrowRight activates and focuses Files tab, mounting its linked tabpanel.
    sendTab.focus();
    fireEvent.keyDown(sendTab, { key: "ArrowRight" });
    expect(filesTab.getAttribute("aria-selected")).toBe("true");
    expect(filesTab.getAttribute("tabindex")).toBe("0");
    expect(sendTab.getAttribute("tabindex")).toBe("-1");
    expect(document.activeElement).toBe(filesTab);

    const filesPanelId = filesTab.getAttribute("aria-controls");
    const filesPanel = document.getElementById(filesPanelId!);
    expect(filesPanel?.getAttribute("role")).toBe("tabpanel");
    expect(filesPanel?.getAttribute("aria-labelledby")).toBe(filesTab.id);

    // Home returns to Send tab.
    fireEvent.keyDown(filesTab, { key: "Home" });
    expect(sendTab.getAttribute("aria-selected")).toBe("true");
    expect(document.activeElement).toBe(sendTab);
  });
});
