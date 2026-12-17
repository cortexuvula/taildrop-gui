// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, act, cleanup } from "@testing-library/react";

const mockCheckUpdate = vi.fn();
const mockRelaunch = vi.fn();
const mockIsEnabled = vi.fn();
const mockEnable = vi.fn();
const mockDisable = vi.fn();
const mockDialogOpen = vi.fn();
const mockInvoke = vi.fn();

vi.mock("@tauri-apps/plugin-updater", () => ({
  check: (...args: unknown[]) => mockCheckUpdate(...args),
}));

vi.mock("@tauri-apps/plugin-process", () => ({
  relaunch: (...args: unknown[]) => mockRelaunch(...args),
}));

vi.mock("@tauri-apps/plugin-autostart", () => ({
  isEnabled: (...args: unknown[]) => mockIsEnabled(...args),
  enable: (...args: unknown[]) => mockEnable(...args),
  disable: (...args: unknown[]) => mockDisable(...args),
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: (...args: unknown[]) => mockDialogOpen(...args),
}));

vi.mock("@tauri-apps/api/app", () => ({
  getVersion: () => Promise.resolve("1.2.3"),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

import { ToastProvider, useToast } from "../ToastProvider";
import { Settings } from "../Settings";
import { Sidebar } from "../Sidebar";
import { DebugPanel } from "../DebugPanel";
import { useUpdater, type UseUpdaterApi } from "../../hooks/useUpdater";
import type { AppSettings, Peer } from "../../types";

const baseSettings: AppSettings = {
  hiddenNodes: [],
  saveDirectory: "/Users/test/Downloads",
  autoAccept: false,
  showOfflineNodes: true,
  showExitNodes: true,
  notifications: true,
};

const samplePeers: Peer[] = [
  {
    id: "p1",
    public_key: "pk1",
    hostname: "studio",
    dns_name: "studio.ts.net.",
    display_name: "Studio Mac",
    machine_name: "studio",
    os: "macos",
    ips: ["100.64.0.1"],
    online: true,
    is_self: false,
    is_exit_node: false,
  },
  {
    id: "p2",
    public_key: "pk2",
    hostname: "linuxbox",
    dns_name: "linuxbox.ts.net.",
    display_name: "Linux Box",
    machine_name: "linuxbox",
    os: "linux",
    ips: ["100.64.0.2"],
    online: false,
    is_self: false,
    is_exit_node: false,
  },
];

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
  mockCheckUpdate.mockReset();
  mockRelaunch.mockReset();
  mockIsEnabled.mockReset();
  mockEnable.mockReset();
  mockDisable.mockReset();
  mockDialogOpen.mockReset();
  mockInvoke.mockReset();
  mockInvoke.mockImplementation((cmd: string) =>
    cmd === "get_debug_logs" ? Promise.resolve([])
      : cmd === "begin_update_drain" ? Promise.resolve(true)
      : cmd === "cancel_update_drain" || cmd === "get_update_drain_status"
        ? Promise.resolve({ draining: false, activeCount: 0 }) : Promise.resolve("macos arm64"),
  );
  mockIsEnabled.mockResolvedValue(false);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("Settings in-modal updates, structured check errors, Browse & Autostart (#6, #18, #23, #24)", () => {
  it("renders Download & Install, progress, Relaunch, and failure details inside Settings modal", async () => {
    const download = vi.fn().mockResolvedValue(undefined);
    const install = vi.fn().mockResolvedValue(undefined);
    const check = vi.fn().mockResolvedValue({ status: "error", error: "TLS handshake failed" });

    const makeUpdater = (overrides: Partial<UseUpdaterApi>): UseUpdaterApi => ({
      status: "idle",
      check,
      download,
      install,
      apply: vi.fn().mockResolvedValue(undefined),
      cancelDrain: vi.fn().mockResolvedValue(undefined),
      dismiss: vi.fn(),
      ...overrides,
    });

    const { rerender } = render(
      <ToastProvider>
        <Settings
          settings={baseSettings}
          allPeers={samplePeers}
          onUpdate={vi.fn()}
          onClose={vi.fn()}
          updater={makeUpdater({ status: "idle" })}
        />
      </ToastProvider>,
    );

    // Explicit manual check returns fresh error detail directly inside Settings footer.
    fireEvent.click(screen.getByRole("button", { name: "Check for updates" }));
    await waitFor(() => {
      const footer = document.querySelector(".settings-footer") as HTMLElement;
      expect(footer.textContent).toContain("TLS handshake failed");
    });

    // Available state exposes in-modal Download & Install button.
    rerender(
      <ToastProvider>
        <Settings
          settings={baseSettings}
          allPeers={samplePeers}
          onUpdate={vi.fn()}
          onClose={vi.fn()}
          updater={makeUpdater({ status: "available", version: "2.0.0" })}
        />
      </ToastProvider>,
    );
    fireEvent.click(screen.getByRole("button", { name: "Download & Install" }));
    expect(download).toHaveBeenCalledTimes(1);

    // Downloading state shows progress bar inside Settings.
    rerender(
      <ToastProvider>
        <Settings
          settings={baseSettings}
          allPeers={samplePeers}
          onUpdate={vi.fn()}
          onClose={vi.fn()}
          updater={makeUpdater({ status: "downloading", version: "2.0.0", progress: 45 })}
        />
      </ToastProvider>,
    );
    expect(screen.getByRole("progressbar", { name: "Update download progress" })).toBeTruthy();
    expect(screen.getByText(/45%/)).toBeTruthy();

    // Download failure shows detail and Retry triggers download() again.
    rerender(
      <ToastProvider>
        <Settings
          settings={baseSettings}
          allPeers={samplePeers}
          onUpdate={vi.fn()}
          onClose={vi.fn()}
          updater={makeUpdater({
            status: "error",
            errorStep: "download",
            error: "checksum mismatch",
          })}
        />
      </ToastProvider>,
    );
    expect(screen.getByText(/checksum mismatch/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(download).toHaveBeenCalledTimes(2);

    // Ready state shows Relaunch now and invokes install().
    rerender(
      <ToastProvider>
        <Settings
          settings={baseSettings}
          allPeers={samplePeers}
          onUpdate={vi.fn()}
          onClose={vi.fn()}
          updater={makeUpdater({ status: "ready", version: "2.0.0" })}
        />
      </ToastProvider>,
    );
    fireEvent.click(screen.getByRole("button", { name: "Relaunch now" }));
    expect(install).toHaveBeenCalledTimes(1);
  });

  it("useUpdater.check() returns fresh error detail and download/install preserve failed step", async () => {
    mockCheckUpdate.mockRejectedValueOnce(new Error("offline"));
    let latest!: UseUpdaterApi;

    function UpdaterHarness() {
      latest = useUpdater();
      return (
        <div>
          <span data-testid="status">{latest.status}</span>
          <span data-testid="step">{latest.errorStep ?? ""}</span>
          <span data-testid="err">{latest.error ?? ""}</span>
        </div>
      );
    }

    render(<UpdaterHarness />);
    await waitFor(() => expect(screen.getByTestId("status").textContent).toBe("error"));
    expect(screen.getByTestId("step").textContent).toBe("check");
    expect(screen.getByTestId("err").textContent).toBe("offline");

    // Manual check failure returns fresh error immediately without stale closure.
    mockCheckUpdate.mockRejectedValueOnce(new Error("DNS failure"));
    let res!: { status: string; error?: string };
    await act(async () => {
      res = await latest.check();
    });
    expect(res).toEqual({ status: "error", error: "DNS failure" });

    // Available -> download failure records errorStep === "download".
    mockCheckUpdate.mockResolvedValueOnce({
      version: "3.0.0",
      close: vi.fn().mockResolvedValue(undefined),
      install: vi.fn().mockResolvedValue(undefined),
      download: vi.fn().mockRejectedValueOnce(new Error("403 forbidden")),
    });
    await act(async () => {
      res = await latest.check();
    });
    expect(res).toEqual({ status: "available" });

    await act(async () => {
      await latest.download();
    });
    expect(screen.getByTestId("status").textContent).toBe("error");
    expect(screen.getByTestId("step").textContent).toBe("download");
    expect(screen.getByTestId("err").textContent).toBe("403 forbidden");
  });

  it("handles Browse dialog rejection inline and models autostart loading/unavailable/retry states (#23, #24)", async () => {
    const autoRead = deferred<boolean>();
    mockIsEnabled.mockReturnValueOnce(autoRead.promise);
    mockDialogOpen.mockRejectedValueOnce(new Error("portal crashed"));
    const onUpdate = vi.fn();

    render(
      <ToastProvider>
        <Settings
          settings={baseSettings}
          allPeers={samplePeers}
          onUpdate={onUpdate}
          onClose={vi.fn()}
          updater={{
            status: "idle",
            check: vi.fn().mockResolvedValue({ status: "idle" }),
            download: vi.fn().mockResolvedValue(undefined),
            install: vi.fn().mockResolvedValue(undefined),
            apply: vi.fn().mockResolvedValue(undefined),
            cancelDrain: vi.fn().mockResolvedValue(undefined),
            dismiss: vi.fn(),
          }}
        />
      </ToastProvider>,
    );

    // While autostart read is pending, switch is disabled and loading status is shown.
    const autoSwitch = screen.getByRole("switch", { name: "Start on boot" }) as HTMLButtonElement;
    expect(autoSwitch.disabled).toBe(true);
    expect(screen.getByText(/Loading start-on-boot setting/i)).toBeTruthy();

    // Browse rejection renders inline alert without modifying saveDirectory.
    fireEvent.click(screen.getByRole("button", { name: "Browse" }));
    await waitFor(() => {
      expect(screen.getByText(/Couldn't open folder picker: portal crashed/i)).toBeTruthy();
    });
    expect(onUpdate).not.toHaveBeenCalled();

    // Autostart read failure shows unavailable alert + Retry button, and retry succeeds.
    await act(async () => {
      autoRead.reject(new Error("LaunchAgents permission denied"));
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/Start on boot is unavailable: LaunchAgents permission denied/i)).toBeTruthy();
      expect(autoSwitch.disabled).toBe(true);
    });

    mockIsEnabled.mockResolvedValueOnce(true);
    fireEvent.click(screen.getByRole("button", { name: "Retry start on boot" }));
    await waitFor(() => {
      expect(autoSwitch.disabled).toBe(false);
      expect(autoSwitch.getAttribute("aria-checked")).toBe("true");
    });
  });
});

describe("ToastProvider persistent eviction protection & dismiss callback (#7)", () => {
  it("protects persistent toasts from transient overflow and invokes onDismiss on manual close", () => {
    const onDismiss = vi.fn();

    function ToastHarness() {
      const toast = useToast();
      return (
        <div>
          <button
            onClick={() => {
              toast.info("Update 2.0 available", "Click to install", {
                durationMs: 0,
                onDismiss,
              });
            }}
          >
            PushPersistent
          </button>
          <button
            onClick={() => {
              toast.error("Transient 1");
              toast.error("Transient 2");
              toast.error("Transient 3");
              toast.error("Transient 4");
            }}
          >
            PushTransients
          </button>
        </div>
      );
    }

    render(
      <ToastProvider>
        <ToastHarness />
      </ToastProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: "PushPersistent" }));
    fireEvent.click(screen.getByRole("button", { name: "PushTransients" }));

    // Persistent update card survives transient overflow while oldest transients evict.
    expect(screen.getByText("Update 2.0 available")).toBeTruthy();
    expect(screen.queryByText("Transient 1")).toBeNull();
    expect(screen.getByText("Transient 4")).toBeTruthy();
    expect(onDismiss).not.toHaveBeenCalled();

    // Manually dismissing the persistent card fires onDismiss so App clears updateToastId.
    const persistentCard = screen.getByText("Update 2.0 available").closest(".toast") as HTMLElement;
    const closeBtn = persistentCard.querySelector(".toast-close") as HTMLButtonElement;
    fireEvent.click(closeBtn);
    expect(onDismiss).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("Update 2.0 available")).toBeNull();
  });
});

describe("Sidebar search clear labels & focus restore (#30) and DebugPanel clipboard fallback (#31)", () => {
  it("labels search input and clear button explicitly and restores focus on both clear actions", () => {
    render(
      <Sidebar
        peers={samplePeers}
        totalPeerCount={samplePeers.length}
        selectedPeer={null}
        onSelectPeer={vi.fn()}
        incomingCount={2}
        onShowSettings={vi.fn()}
      />,
    );

    const input = screen.getByLabelText("Search nodes") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "studio" } });

    const glyphClear = screen.getByRole("button", { name: "Clear search" });
    glyphClear.focus();
    fireEvent.click(glyphClear);
    expect(input.value).toBe("");
    expect(document.activeElement).toBe(input);

    // No-match inline clear button also restores focus to search input.
    fireEvent.change(input, { target: { value: "no-such-node" } });
    const inlineClear = screen.getAllByRole("button", { name: "Clear search" })[1];
    inlineClear.focus();
    fireEvent.click(inlineClear);
    expect(input.value).toBe("");
    expect(document.activeElement).toBe(input);
  });

  it("handles missing or rejected navigator.clipboard cleanly with selectable fallback and named controls", async () => {
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: vi.fn().mockRejectedValue(new Error("clipboard denied")) },
      configurable: true,
    });

    render(<DebugPanel peers={samplePeers} onClose={vi.fn()} />);

    const copyJsonBtn = screen.getByRole("button", { name: "Copy JSON" });
    expect(screen.getByRole("button", { name: "Close debug panel" })).toBeTruthy();

    fireEvent.click(copyJsonBtn);
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toContain("Couldn't copy JSON: clipboard denied");
    });
    const fallback = screen.getByLabelText("JSON manual copy") as HTMLTextAreaElement;
    expect(fallback.value).toContain("Studio Mac");

    // Absent navigator.clipboard also degrades cleanly instead of throwing.
    Object.defineProperty(navigator, "clipboard", { value: undefined, configurable: true });
    fireEvent.click(screen.getByRole("button", { name: /Copy logs/i }));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toContain("Clipboard access is unavailable");
    });
    expect(screen.getByLabelText("logs manual copy")).toBeTruthy();
  });
});

describe("Audit #43, #66a, #68: Settings tilde saveDir validation & App.css layout/bidi contracts", () => {
  it("rejects tilde save directories (~ and ~/...) so frontend matches Rust path.is_absolute() (#43)", () => {
    const onUpdate = vi.fn();
    render(
      <ToastProvider>
        <Settings
          settings={{ ...baseSettings, saveDirectory: "" }}
          allPeers={samplePeers}
          onUpdate={onUpdate}
          onClose={vi.fn()}
          updater={{
            status: "idle",
            check: vi.fn().mockResolvedValue({ status: "idle" }),
            download: vi.fn().mockResolvedValue(undefined),
            install: vi.fn().mockResolvedValue(undefined),
            apply: vi.fn().mockResolvedValue(undefined),
            cancelDrain: vi.fn().mockResolvedValue(undefined),
            dismiss: vi.fn(),
          }}
        />
      </ToastProvider>,
    );

    const input = screen.getByLabelText("Save directory") as HTMLInputElement;

    for (const tildePath of ["~", "~/", "~/Downloads"]) {
      fireEvent.change(input, { target: { value: tildePath } });
      fireEvent.keyDown(input, { key: "Enter" });
      expect(screen.getByRole("alert").textContent).toContain("Enter an absolute folder path");
      expect(onUpdate).not.toHaveBeenCalled();
    }

    // Valid absolute POSIX and Windows paths still commit cleanly.
    fireEvent.change(input, { target: { value: "/Users/test/Inbox" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onUpdate).toHaveBeenCalledWith({ saveDirectory: "/Users/test/Inbox" });
  });

  it("uses WebKitGTK-safe 100vh for .staging-dialog (#66a) and bidi-safe .path-display rules (#68)", async () => {
    const fsSpecifier = "node:fs";
    const { readFileSync } = (await import(/* @vite-ignore */ fsSpecifier)) as {
      readFileSync: (path: string, encoding: "utf8") => string;
    };
    const appCss = readFileSync("src/App.css", "utf8");

    const stagingBlock = appCss.match(/\.staging-dialog\s*\{[^}]*\}/);
    expect(stagingBlock).not.toBeNull();
    const stagingDeclarations = stagingBlock![0].replace(/\/\*[\s\S]*?\*\//g, "");
    expect(stagingDeclarations).toContain("max-height: calc(100vh - 32px);");
    expect(stagingDeclarations).not.toContain("dvh");

    const pathDisplayBlock = appCss.match(/\.path-display\s*\{[^}]*\}/);
    expect(pathDisplayBlock).not.toBeNull();
    expect(pathDisplayBlock![0]).toContain("unicode-bidi: plaintext;");
    expect(appCss).toMatch(/\.path-display\s*>\s*bdi,\s*\.path-display\s*>\s*span\s*\{[^}]*direction:\s*ltr;[^}]*unicode-bidi:\s*isolate;/);
  });
});
