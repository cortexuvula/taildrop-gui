// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup, act, waitFor } from "@testing-library/react";
import { useState } from "react";
import { Settings } from "../Settings";
import { ToastProvider } from "../ToastProvider";
import { FilePane } from "../browser/FilePane";
import { TwoPaneView } from "../browser/TwoPaneView";
import { NameDialog } from "../browser/dialogs";
import { TransferQueue } from "../browser/TransferQueue";
import { useBrowserHosts } from "../../hooks/useBrowserHosts";
import { loadStored } from "../../lib/storage";
import * as browserApi from "../../lib/browser/api";
import * as browserPaths from "../../lib/browser/paths";
import * as formatLib from "../../lib/format";
import type { BrowserPane, PaneRow } from "../../hooks/useBrowserPane";
import type { CopyEvent, CopyJobSnapshot } from "../../types/browser";
import { LOCAL_TARGET } from "../../types/browser";
import type { UseUpdaterApi } from "../../hooks/useUpdater";
import type { AppSettings } from "../../types";

vi.mock("@tauri-apps/plugin-autostart", () => ({
  isEnabled: vi.fn().mockResolvedValue(false),
  enable: vi.fn().mockResolvedValue(undefined),
  disable: vi.fn().mockResolvedValue(undefined),
}));
vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn().mockResolvedValue(null),
}));
vi.mock("@tauri-apps/api/app", () => ({
  getVersion: vi.fn().mockResolvedValue("0.18.3"),
}));

const noopUpdater: UseUpdaterApi = {
  status: "idle",
  check: vi.fn().mockResolvedValue({ status: "idle" }),
  download: vi.fn().mockResolvedValue(undefined),
  apply: vi.fn().mockResolvedValue(undefined),
  install: vi.fn().mockResolvedValue(undefined),
  cancelDrain: vi.fn().mockResolvedValue(undefined),
  dismiss: vi.fn(),
};

function makePane(rows: PaneRow[], cursor = 0): BrowserPane {
  return {
    target: LOCAL_TARGET,
    path: "/Users/alice/big",
    loadedPath: "/Users/alice/big",
    loadedTarget: LOCAL_TARGET,
    loadedUser: null,
    listingGeneration: 1,
    currentSelectionRev: () => 0,
    failedRequest: null,
    probe: null,
    probeFlavor: undefined,
    home: "/Users/alice",
    rows,
    skipped: 0,
    truncated: false,
    loading: false,
    error: null,
    blocked: false,
    hidden: false,
    sortKey: "name",
    sortAsc: true,
    filterText: "",
    cursor,
    cursorRow: rows[cursor] ?? null,
    marks: new Set<string>(),
    selection: rows[cursor]?.rowKind === "entry" ? [rows[cursor].entry.name] : [],
    selectAfterLoad: null,
    pathEditing: false,
    isLocal: true,
    load: vi.fn().mockResolvedValue(undefined),
    currentNavGen: () => 1,
    currentListing: () => true,
    refresh: vi.fn().mockResolvedValue(undefined),
    refreshBackground: vi.fn(),
    goUp: vi.fn(),
    goHome: vi.fn(),
    openEntry: vi.fn(),
    activateRow: vi.fn(),
    setCursor: vi.fn(),
    moveCursor: vi.fn(),
    toggleMark: vi.fn(),
    toggleMarkAtCursor: vi.fn(),
    markAll: vi.fn(),
    clearMarks: vi.fn(),
    setHidden: vi.fn(),
    cycleSort: vi.fn(),
    setFilterText: vi.fn(),
    setSelectAfterLoad: vi.fn(),
    setPathEditing: vi.fn(),
    setPaneTarget: vi.fn(),
    fullPath: (n: string) => `/Users/alice/big/${n}`,
    paths: browserPaths,
  };
}

beforeEach(() => {
  vi.restoreAllMocks();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("Holistic U4 fixes (#21–#26)", () => {
  it("#21 Settings save directory uses local draft, retains valid path on clear/invalid, commits on Enter/blur, and resets explicitly", () => {
    const onUpdate = vi.fn();
    function Harness() {
      const [settings, setSettings] = useState<AppSettings>({
        saveDirectory: "/Users/alice/Drop",
        autoAccept: false,
        hiddenNodes: [],
        notifications: false,
        showOfflineNodes: false,
        showExitNodes: false,
      });
      return (
        <ToastProvider>
          <Settings
            settings={settings}
            allPeers={[]}
            onUpdate={(patch) => {
              onUpdate(patch);
              setSettings((prev) => ({ ...prev, ...patch }));
            }}
            onClose={vi.fn()}
            updater={noopUpdater}
          />
        </ToastProvider>
      );
    }

    render(<Harness />);
    const input = screen.getByLabelText("Save directory") as HTMLInputElement;
    expect(input.value).toBe("/Users/alice/Drop");

    // Partial typing must NOT call onUpdate per keystroke.
    fireEvent.change(input, { target: { value: "/Users/alice/Dr" } });
    expect(onUpdate).not.toHaveBeenCalled();

    // Clearing the field and blurring retains prior operational saveDirectory and shows error.
    fireEvent.change(input, { target: { value: "" } });
    fireEvent.blur(input);
    expect(onUpdate).not.toHaveBeenCalled();
    expect(input.getAttribute("aria-invalid")).toBe("true");
    expect(input.getAttribute("aria-describedby")).toBe("save-directory-error");
    expect(screen.getByRole("alert").textContent).toContain("Reset to Downloads");

    // Relative path is rejected on Enter without calling onUpdate.
    fireEvent.change(input, { target: { value: "relative/path" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onUpdate).not.toHaveBeenCalled();
    expect(screen.getByRole("alert").textContent).toContain("absolute folder path");

    // Valid absolute path commits on Enter.
    fireEvent.change(input, { target: { value: "/Users/alice/NewDrop" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onUpdate).toHaveBeenCalledWith({ saveDirectory: "/Users/alice/NewDrop" });
    expect(input.getAttribute("aria-invalid")).toBeNull();

    // Explicit Reset to Downloads clears custom saveDirectory.
    fireEvent.click(screen.getByRole("button", { name: "Reset to Downloads" }));
    expect(onUpdate).toHaveBeenCalledWith({ saveDirectory: "" });
    expect(input.value).toBe("");
    expect(screen.queryByRole("button", { name: "Reset to Downloads" })).toBeNull();
  });

  it("#22 useBrowserHosts serializes/coalesces periodic ticks under slow discovery without starving results", async () => {
    vi.useFakeTimers();
    const deferred: Array<(v: Awaited<ReturnType<typeof browserApi.browserPeers>>) => void> = [];
    const peersSpy = vi.spyOn(browserApi, "browserPeers").mockImplementation(
      () => new Promise((resolve) => { deferred.push(resolve); }),
    );
    vi.spyOn(browserApi, "browserConfig").mockResolvedValue({ hosts: {}, last: "" });

    function Probe() {
      const hosts = useBrowserHosts();
      return <div data-testid="peers-count">{hosts.peers.length}</div>;
    }

    render(<Probe />);
    expect(peersSpy).toHaveBeenCalledTimes(1);

    // Two periodic 10s ticks fire while initial discovery is still in flight.
    await act(async () => {
      vi.advanceTimersByTime(25_000);
    });
    // Must NOT have started overlapping discovery calls or superseded seq 1.
    expect(peersSpy).toHaveBeenCalledTimes(1);

    // Resolving the slow first call MUST commit its peers AND run exactly one coalesced follow-up.
    await act(async () => {
      deferred[0]([
        {
          host: "studio",
          name: "studio",
          dns: "studio.ts.net",
          ip: "100.64.0.2",
          os: "macOS",
          online: true,
          user: "alice",
          tailscaleSsh: true,
          browsable: true,
          isSelf: false,
        },
      ]);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByTestId("peers-count").textContent).toBe("1");
    expect(peersSpy).toHaveBeenCalledTimes(2);
  });

  it("#23 FilePane virtualizes 10,000 rows with accessible cursor navigation and isolates TransferQueue progress re-renders", async () => {
    const rows: PaneRow[] = Array.from({ length: 10_000 }, (_, i) => ({
      rowKind: "entry",
      entry: {
        name: `file-${String(i).padStart(5, "0")}.txt`,
        type: "file",
        size: 1024 + i,
        mtime: 1_700_000_000,
        link: false,
        perm: 0o644,
      },
    }));

    const { rerender, container } = render(
      <FilePane
        paneId="left"
        pane={makePane(rows, 0)}
        machines={[]}
        active
        writable
        userFor={() => null}
        onFocusPane={vi.fn()}
        onPickMachine={vi.fn()}
        onChangeUser={vi.fn()}
        onMkdir={vi.fn()}
        onRename={vi.fn()}
        onDelete={vi.fn()}
        filterOpen={false}
        onFilterClose={vi.fn()}
      />,
    );

    const renderedInitial = container.querySelectorAll(".pane-row");
    expect(renderedInitial.length).toBeGreaterThan(0);
    expect(renderedInitial.length).toBeLessThan(100);
    const listbox = screen.getByRole("listbox");
    const activeId0 = listbox.getAttribute("aria-activedescendant");
    expect(activeId0).toBeTruthy();
    const activeEl0 = document.getElementById(activeId0!);
    expect(activeEl0?.getAttribute("data-name")).toBe("file-00000.txt");
    expect(activeEl0?.getAttribute("aria-setsize")).toBe("10000");
    expect(activeEl0?.getAttribute("aria-posinset")).toBe("1");

    // Move cursor to row 5000: row 5000 is mounted & reachable via aria-activedescendant, DOM remains bounded.
    rerender(
      <FilePane
        paneId="left"
        pane={makePane(rows, 5000)}
        machines={[]}
        active
        writable
        userFor={() => null}
        onFocusPane={vi.fn()}
        onPickMachine={vi.fn()}
        onChangeUser={vi.fn()}
        onMkdir={vi.fn()}
        onRename={vi.fn()}
        onDelete={vi.fn()}
        filterOpen={false}
        onFilterClose={vi.fn()}
      />,
    );
    expect(container.querySelectorAll(".pane-row").length).toBeLessThan(100);
    const activeId5000 = listbox.getAttribute("aria-activedescendant");
    const activeEl5000 = document.getElementById(activeId5000!);
    expect(activeEl5000?.getAttribute("data-name")).toBe("file-05000.txt");
    expect(activeEl5000?.getAttribute("aria-posinset")).toBe("5001");
    cleanup();

    // Part B: 4 Hz TransferQueue progress ticks in TwoPaneView must NOT re-render unchanged FilePanes.
    let copyListener: ((ev: CopyEvent) => void) | undefined;
    const runningJob: CopyJobSnapshot = {
      id: 7,
      state: "running",
      label: "big.bin → /dst @ studio",
      pct: 10,
      rate: "1 MB/s",
      file: "big.bin",
      skipped: 0,
      request: {
        srcTarget: LOCAL_TARGET,
        srcUser: null,
        srcDir: "/Users/alice",
        dstTarget: "studio",
        dstUser: "alice",
        dstDir: "/dst",
        names: ["big.bin"],
        replace: false,
      },
      created: 1,
      rev: 1,
    };
    vi.spyOn(browserApi, "browserPeers").mockResolvedValue([]);
    vi.spyOn(browserApi, "browserConfig").mockResolvedValue({ hosts: {}, last: "" });
    vi.spyOn(browserApi, "browserLs").mockResolvedValue({
      path: "/Users/alice",
      entries: [
        { name: "alpha.txt", type: "file", size: 12, mtime: 1_700_000_000, link: false, perm: 0o644 },
        { name: "beta.txt", type: "file", size: 34, mtime: 1_700_000_000, link: false, perm: 0o644 },
      ],
      skipped: 0,
      user: "",
      home: "/Users/alice",
      truncated: false,
    });
    vi.spyOn(browserApi, "browserCopyJobs").mockResolvedValue([runningJob]);
    vi.spyOn(browserApi, "listenCopy").mockImplementation(async (cb) => {
      copyListener = cb;
      return () => {};
    });

    render(<TwoPaneView />);
    await waitFor(() => {
      expect(screen.getByTestId("queue-row-7").textContent).toContain("10%");
      expect(screen.getAllByText("alpha.txt").length).toBeGreaterThan(0);
    });

    const formatSpy = vi.spyOn(formatLib, "formatSize");
    await act(async () => {
      for (let step = 2; step <= 6; step++) {
        copyListener?.({
          jobId: 7,
          event: "progress",
          rev: step,
          pct: step * 15,
          rate: `${step} MB/s`,
          file: "big.bin",
        });
      }
    });
    expect(screen.getByTestId("queue-row-7").textContent).toContain("90%");
    expect(formatSpy).not.toHaveBeenCalled();
  });

  it("#23 FilePane renders entries with timestamps outside the Date range", () => {
    const rows: PaneRow[] = [{
      rowKind: "entry",
      entry: {
        name: "future.txt", type: "file", size: 1,
        mtime: Number.MAX_SAFE_INTEGER, link: false, perm: 0o644,
      },
    }];
    expect(() => render(
      <FilePane
        paneId="left"
        pane={makePane(rows)}
        machines={[]}
        active
        writable
        userFor={() => null}
        onFocusPane={vi.fn()}
        onPickMachine={vi.fn()}
        onChangeUser={vi.fn()}
        onMkdir={vi.fn()}
        onRename={vi.fn()}
        onDelete={vi.fn()}
        filterOpen={false}
        onFilterClose={vi.fn()}
      />,
    )).not.toThrow();
    expect(screen.getByRole("option").textContent).toContain("future.txt");
  });

  it("#24 NameDialog closes on Escape pressed inside its focused input and still submits on Enter", () => {
    const onClose = vi.fn();
    const onConfirm = vi.fn();
    render(
      <NameDialog
        title="Rename"
        initial="notes.txt"
        confirmLabel="Rename"
        onConfirm={onConfirm}
        onClose={onClose}
      />,
    );
    const input = screen.getByRole("textbox", { name: "Rename" }) as HTMLInputElement;
    expect(document.activeElement).toBe(input);

    fireEvent.keyDown(input, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);

    fireEvent.change(input, { target: { value: "renamed.txt" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledWith("renamed.txt");
  });

  it("#25 loadStored handles throwing localStorage.getItem and removeItem without crashing startup", () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const originalStorage = window.localStorage;
    Object.defineProperty(window, "localStorage", {
      configurable: true,
      value: {
        getItem: () => {
          throw new DOMException("blocked", "SecurityError");
        },
        removeItem: () => {
          throw new DOMException("blocked", "SecurityError");
        },
        setItem: () => {
          throw new DOMException("blocked", "SecurityError");
        },
      },
    });
    try {
      expect(() => loadStored("taildrop-settings")).not.toThrow();
      expect(loadStored("taildrop-settings")).toBeNull();
    } finally {
      Object.defineProperty(window, "localStorage", {
        configurable: true,
        value: originalStorage,
      });
      warnSpy.mockRestore();
    }
  });

  it("#26 TransferQueue surfaces error/retained-path warnings on cancelled jobs and omits redundant alerts on clean cancels", () => {
    const baseReq = {
      srcTarget: LOCAL_TARGET,
      srcUser: null,
      srcDir: "/src",
      dstTarget: "studio",
      dstUser: "alice",
      dstDir: "/dst",
      names: ["a.txt"],
      replace: true,
    };
    const jobs: CopyJobSnapshot[] = [
      {
        id: 10,
        state: "cancelled",
        label: "a.txt → /dst @ studio",
        pct: 50,
        rate: "",
        file: "",
        skipped: 0,
        error: "Cancelled (staging cleanup incomplete: permission denied; retained '/dst/.tailfiles-incoming-deadbeef')",
        destinationChanged: true,
        request: baseReq,
        created: 1,
      },
      {
        id: 11,
        state: "cancelled",
        label: "b.txt → /dst @ studio",
        pct: 0,
        rate: "",
        file: "",
        skipped: 0,
        error: "Cancelled",
        destinationChanged: false,
        request: { ...baseReq, names: ["b.txt"] },
        created: 2,
      },
    ];

    render(
      <TransferQueue
        jobs={jobs}
        nameFor={(t) => (t === LOCAL_TARGET ? "This computer" : t)}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const row10 = screen.getByTestId("queue-row-10");
    expect(row10.textContent).toContain("Cancelled");
    const alert10 = row10.querySelector('[role="alert"]');
    expect(alert10?.textContent).toContain("/dst/.tailfiles-incoming-deadbeef");

    const row11 = screen.getByTestId("queue-row-11");
    expect(row11.textContent).toContain("Cancelled");
    expect(row11.querySelector('[role="alert"]')).toBeNull();
  });
});
