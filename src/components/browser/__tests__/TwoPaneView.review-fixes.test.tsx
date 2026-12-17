// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, act, cleanup, within } from "@testing-library/react";

const mockApi = {
  browserPeers: vi.fn(),
  browserConfig: vi.fn(),
  browserSetUser: vi.fn(),
  browserSetLast: vi.fn(),
  browserLs: vi.fn(),
  browserProbe: vi.fn(),
  browserCopy: vi.fn(),
  browserCopyJobs: vi.fn(),
  browserCancelCopy: vi.fn(),
  browserMkdir: vi.fn(),
  browserRename: vi.fn(),
  browserDelete: vi.fn(),
  browserOpen: vi.fn(),
  browserKnownHosts: vi.fn(),
  browserForgetHost: vi.fn(),
  listenCopy: vi.fn(),
};

vi.mock("../../../lib/browser/api", () => ({
  browserPeers: (...a: unknown[]) => mockApi.browserPeers(...a),
  browserConfig: (...a: unknown[]) => mockApi.browserConfig(...a),
  browserSetUser: (...a: unknown[]) => mockApi.browserSetUser(...a),
  browserSetLast: (...a: unknown[]) => mockApi.browserSetLast(...a),
  browserLs: (...a: unknown[]) => mockApi.browserLs(...a),
  browserProbe: (...a: unknown[]) => mockApi.browserProbe(...a),
  browserCopy: (...a: unknown[]) => mockApi.browserCopy(...a),
  browserCopyJobs: (...a: unknown[]) => mockApi.browserCopyJobs(...a),
  browserCancelCopy: (...a: unknown[]) => mockApi.browserCancelCopy(...a),
  browserMkdir: (...a: unknown[]) => mockApi.browserMkdir(...a),
  browserRename: (...a: unknown[]) => mockApi.browserRename(...a),
  browserDelete: (...a: unknown[]) => mockApi.browserDelete(...a),
  browserOpen: (...a: unknown[]) => mockApi.browserOpen(...a),
  browserKnownHosts: (...a: unknown[]) => mockApi.browserKnownHosts(...a),
  browserForgetHost: (...a: unknown[]) => mockApi.browserForgetHost(...a),
  listenCopy: (...a: unknown[]) => mockApi.listenCopy(...a),
}));

import { TwoPaneView } from "../TwoPaneView";
import { useBrowserTransfers } from "../../../hooks/useBrowserTransfers";
import { useBrowserHosts } from "../../../hooks/useBrowserHosts";
import type { BrowserEntry, BrowserListing, BrowserPeer, CopyEvent, CopyJobSnapshot } from "../../../types/browser";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function entry(name: string, type: "file" | "dir" = "file"): BrowserEntry {
  return { name, type, link: false, size: 100, mtime: 1000, perm: 0o644 };
}

function listing(path: string, names: string[], user = ""): BrowserListing {
  return {
    path,
    entries: names.map((n) => entry(n, n.endsWith("/") ? "dir" : "file")),
    skipped: 0,
    truncated: false,
    user,
    home: path,
  };
}

const peers: BrowserPeer[] = [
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
  {
    host: "iphone",
    name: "iphone",
    dns: "iphone.ts.net.",
    ip: "100.64.0.9",
    os: "ios",
    online: true,
    user: "",
    tailscaleSsh: false,
    browsable: false,
    isSelf: false,
  },
];

let copyListener: ((ev: CopyEvent) => void) | null = null;

beforeEach(() => {
  copyListener = null;
  HTMLElement.prototype.scrollIntoView = vi.fn();
  for (const fn of Object.values(mockApi)) fn.mockReset();
  mockApi.browserPeers.mockResolvedValue(peers);
  mockApi.browserConfig.mockResolvedValue({ hosts: {}, last: "" });
  mockApi.browserSetUser.mockResolvedValue(undefined);
  mockApi.browserSetLast.mockResolvedValue(undefined);
  mockApi.browserCopyJobs.mockResolvedValue([]);
  mockApi.browserProbe.mockResolvedValue({
    system: "darwin",
    posix: true,
    home: "/Users/alice",
    flavor: "openssh",
    user: "alice",
    extensions: {},
    winAgent: false,
  });
  mockApi.listenCopy.mockImplementation((cb: (ev: CopyEvent) => void) => {
    copyListener = cb;
    return Promise.resolve(() => {
      copyListener = null;
    });
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("TwoPaneView Replace safety & selective replaceNames (#1, #2, #10)", () => {
  it("retains earlier Replace consent when a later retry discovers another collision", async () => {
    mockApi.browserCopy.mockResolvedValue(9);
    let transfers!: ReturnType<typeof useBrowserTransfers>;
    function RetryHarness() {
      transfers = useBrowserTransfers();
      return null;
    }
    render(<RetryHarness />);
    const request = {
      srcTarget: "local", srcUser: null, srcDir: "/src",
      dstTarget: "studio-mac", dstUser: "alice", dstDir: "/dst",
      names: ["a.txt", "b.txt", "c.txt"], replace: true,
      replaceNames: ["a.txt"],
    };
    await act(async () => {
      await transfers.replaceJob({
        id: 8, state: "failed", label: "copy", pct: 0, rate: "", file: "",
        skipped: 0, created: 1, kind: "exists", names: ["b.txt"], request,
      });
    });
    expect(mockApi.browserCopy).toHaveBeenCalledWith({
      ...request, replaceNames: ["a.txt", "b.txt"],
    });
  });

  it("declines Replace when destination account differs, shows account when matched, and sends replaceNames allowlist", async () => {
    let remoteUser = "bob";
    mockApi.browserConfig.mockResolvedValue({ hosts: { "studio-mac": { user: "bob" } }, last: "studio-mac" });
    mockApi.browserLs.mockImplementation((target: string, p: string, u: string | null) => {
      if (target === "local") return Promise.resolve(listing("/local", ["a.txt", "b.txt"], ""));
      return Promise.resolve(listing(p || "/dst", ["a.txt", "b.txt"], u ?? remoteUser));
    });

    const failedJob: CopyJobSnapshot = {
      id: 7,
      state: "failed",
      label: "2 items → /dst @ studio-mac",
      pct: 0,
      rate: "",
      file: "",
      skipped: 0,
      error: "a.txt already exists",
      kind: "exists",
      names: ["a.txt"],
      destinationChanged: false,
      request: {
        srcTarget: "local",
        srcUser: null,
        srcDir: "/local",
        dstTarget: "studio-mac",
        dstUser: "alice",
        dstDir: "/dst",
        names: ["a.txt", "b.txt"],
        replace: false,
      },
      created: 1,
    };
    mockApi.browserCopyJobs.mockResolvedValue([failedJob]);
    mockApi.browserCopy.mockResolvedValue(8);

    render(<TwoPaneView />);
    const rightPane = document.querySelectorAll(".file-pane")[1] as HTMLElement;
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Replace" })).toBeTruthy();
      expect(within(rightPane).getByText("a.txt")).toBeTruthy();
      expect(rightPane.querySelector(".machine-picker-button")?.getAttribute("title")).toBe(
        "studio-mac (bob)",
      );
    });

    // Destination pane is loaded as bob@studio-mac:/dst, while job is for alice@studio-mac:/dst -> refused!
    fireEvent.click(screen.getByRole("button", { name: "Replace" }));
    await waitFor(() => {
      expect(screen.getByRole("status").textContent).toContain("no longer applies");
    });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(mockApi.browserCopy).not.toHaveBeenCalled();

    // Switch destination pane to alice@studio-mac:/dst via Change user dialog (portaled popover).
    remoteUser = "alice";
    fireEvent.click(rightPane.querySelector(".machine-picker-button") as HTMLButtonElement);
    const popover = document.querySelector<HTMLElement>('.machine-popover[data-pane-id="right"]')!;
    fireEvent.click(within(popover).getByRole("button", { name: /Change user/i }));
    const userDialog = await screen.findByRole("dialog");
    const input = within(userDialog).getByRole("textbox");
    fireEvent.change(input, { target: { value: "alice" } });
    fireEvent.click(within(userDialog).getByRole("button", { name: "Save" }));
    await waitFor(() => {
      // #17: account switch loads "" so the server resolves the new user's home.
      expect(mockApi.browserLs).toHaveBeenCalledWith("studio-mac", "", "alice");
    });

    // Now Replace opens, names alice@studio-mac:/dst, and dispatches selective replaceNames: ["a.txt"].
    fireEvent.click(screen.getByRole("button", { name: "Replace" }));
    const replaceDialog = await screen.findByRole("dialog");
    expect(replaceDialog.textContent).toContain("alice@studio-mac:/dst");
    fireEvent.click(within(replaceDialog).getByRole("button", { name: "Replace" }));

    await waitFor(() => {
      expect(mockApi.browserCopy).toHaveBeenCalledWith(
        expect.objectContaining({
          replace: true,
          replaceNames: ["a.txt"],
          names: ["a.txt", "b.txt"],
          dstUser: "alice",
        }),
      );
    });
  });
});

describe("TwoPaneView pending-navigation mutation guard, source loading guard & background refresh (#8, #9, #11, #15, #32-#34)", () => {
  it.each(["rename", "delete", "delete-error", "account"])(
    "%s completion leaves a newer pending navigation in control",
    async (operation) => {
      const mutation = deferred<unknown>();
      const navigation = deferred<BrowserListing>();
      mockApi.browserConfig.mockResolvedValue({ hosts: { "studio-mac": { user: "alice" } }, last: "studio-mac" });
      mockApi.browserLs.mockImplementation((target: string, path: string) => {
        if (path === "/dst/sub") return navigation.promise;
        return Promise.resolve({ ...listing(target === "local" ? "/local" : "/dst", [], target === "local" ? "" : "alice"),
          entries: [entry("sub", "dir"), entry("file.txt")],
        });
      });
      mockApi.browserRename.mockReturnValue(mutation.promise);
      mockApi.browserDelete.mockReturnValue(mutation.promise);
      mockApi.browserSetUser.mockReturnValue(mutation.promise);
      render(<TwoPaneView />);
      const right = screen.getByTestId("pane-right");
      await within(right).findByText("file.txt");
      fireEvent.click(within(right).getByText("file.txt"));
      if (operation === "account") {
        fireEvent.click(right.querySelector(".machine-picker-button")!);
        fireEvent.click(screen.getByRole("button", { name: "Change user…" }));
      } else {
        fireEvent.click(within(right).getByRole("button", { name: operation === "rename" ? "Rename" : "Delete" }));
      }
      const dialog = await screen.findByRole("dialog");
      if (operation === "account" || operation === "rename") {
        fireEvent.change(within(dialog).getByRole("textbox"), { target: { value: operation === "account" ? "bob" : "renamed.txt" } });
      }
      fireEvent.click(within(dialog).getByRole("button", { name: operation === "account" ? "Save" : operation === "rename" ? "Rename" : "Delete" }));
      fireEvent.click(within(right).getByText("sub"), { detail: 2 });
      await waitFor(() => expect(mockApi.browserLs).toHaveBeenCalledWith("studio-mac", "/dst/sub", "alice"));
      const pendingCount = mockApi.browserLs.mock.calls.length;
      await act(async () => {
        if (operation === "delete-error") mutation.reject(new Error("partial delete"));
        else mutation.resolve({ done: 1, trashed: false });
        await Promise.resolve();
      });
      expect(mockApi.browserLs.mock.calls).toHaveLength(pendingCount);
      await act(async () => { navigation.resolve(listing("/dst/sub", ["inside.txt"], "alice")); });
      await within(right).findByText("inside.txt");
      expect(within(right).queryByText("file.txt")).toBeNull();
    },
  );

  it("prevents mkdir settling during a pending navigation from reloading the old directory, and disables Copy while loading", async () => {
    const mkdirDef = deferred<void>();
    const pendingNavDef = deferred<BrowserListing>();
    let navCalls = 0;

    mockApi.browserLs.mockImplementation((target: string, p: string) => {
      if (target === "local") {
        if (p === "/local/sub") {
          navCalls += 1;
          return pendingNavDef.promise;
        }
        return Promise.resolve({
          path: "/local",
          entries: [entry("sub", "dir"), entry("file.txt", "file")],
          skipped: 0,
          truncated: false,
          user: "",
          home: "/local",
        });
      }
      return Promise.resolve(listing("/dst", ["x.txt"], "alice"));
    });
    mockApi.browserMkdir.mockReturnValue(mkdirDef.promise);

    render(<TwoPaneView />);
    await waitFor(() => expect(screen.getAllByText("file.txt").length).toBeGreaterThan(0));

    // Start mkdir in left pane (/local).
    const leftPane = document.querySelectorAll(".file-pane")[0] as HTMLElement;
    fireEvent.click(within(leftPane).getByRole("button", { name: /New folder/i }));
    const dlg = await screen.findByRole("dialog");
    fireEvent.change(within(dlg).getByRole("textbox"), { target: { value: "created" } });
    fireEvent.click(within(dlg).getByRole("button", { name: "Create" }));
    await waitFor(() => expect(mockApi.browserMkdir).toHaveBeenCalledTimes(1));

    // Before mkdir settles, user starts navigating into /local/sub (pending load!).
    const lsCountBeforeNav = mockApi.browserLs.mock.calls.length;
    fireEvent.click(within(leftPane).getByText("sub"), { detail: 2 });
    await waitFor(() => expect(navCalls).toBe(1));

    // While left pane is loading, Copy → button is disabled and pressing `c` refuses.
    const copyRightBtn = screen.getByRole("button", { name: "Copy →" }) as HTMLButtonElement;
    expect(copyRightBtn.disabled).toBe(true);
    fireEvent.keyDown(screen.getByTestId("browser-view"), { key: "c" });
    expect(mockApi.browserCopy).not.toHaveBeenCalled();

    // Now mkdir resolves while /local/sub is STILL pending -> left pane must NOT
    // reload /local (opposite right pane is still at /local and refreshes once for #45).
    await act(async () => {
      mkdirDef.resolve();
      await mkdirDef.promise;
    });
    expect(copyRightBtn.disabled).toBe(true);
    expect(mockApi.browserLs.mock.calls.slice(lsCountBeforeNav)).toEqual([
      ["local", "/local/sub", null],
      ["local", "/local", null],
    ]);

    // Resolve the pending /local/sub navigation -> left pane lands on /local/sub cleanly.
    await act(async () => {
      pendingNavDef.resolve(listing("/local/sub", ["inside.txt"], ""));
      await pendingNavDef.promise;
    });
    await waitFor(() => expect(within(leftPane).getByText("inside.txt")).toBeTruthy());
  });

  it("refreshes destination on partial-placement exists (destinationChanged=true) preserving marks, and skips preflight exists (destinationChanged=false)", async () => {
    let dstVersion = 0;
    mockApi.browserConfig.mockResolvedValue({ hosts: { "studio-mac": { user: "alice" } }, last: "studio-mac" });
    mockApi.browserLs.mockImplementation((target: string) => {
      if (target === "local") return Promise.resolve(listing("/local", ["a.txt", "b.txt"], ""));
      dstVersion += 1;
      return Promise.resolve(
        listing(
          "/dst",
          dstVersion === 1 ? ["keep.txt"] : ["keep.txt", "a.txt"],
          "alice",
        ),
      );
    });
    mockApi.browserCopy.mockResolvedValueOnce(10).mockResolvedValueOnce(11);

    let jobsState: CopyJobSnapshot[] = [];
    mockApi.browserCopyJobs.mockImplementation(() => Promise.resolve(jobsState));

    render(<TwoPaneView />);
    const rightPane = document.querySelectorAll(".file-pane")[1] as HTMLElement;
    await waitFor(() => expect(within(rightPane).getByText("keep.txt")).toBeTruthy());

    // Mark keep.txt (row 1 after "..") in right pane so we prove background refresh preserves marks (#34).
    const rightList = rightPane.querySelector(".pane-list") as HTMLElement;
    fireEvent.click(within(rightPane).getByText("keep.txt"));
    fireEvent.keyDown(rightList, { key: " " });
    expect(within(rightPane).getByText(/1 marked/i)).toBeTruthy();

    // Switch back to left pane and select a.txt (row 1 after ".."), then copy -> job 10 fails with destinationChanged: false.
    const leftPane = document.querySelectorAll(".file-pane")[0] as HTMLElement;
    fireEvent.click(within(leftPane).getByText("a.txt"));
    const lsBeforePreflight = mockApi.browserLs.mock.calls.length;
    jobsState = [
      {
        id: 10,
        state: "failed",
        label: "a.txt → /dst @ studio-mac",
        pct: 0,
        rate: "",
        file: "",
        skipped: 0,
        error: "exists",
        kind: "exists",
        names: ["a.txt"],
        destinationChanged: false,
        request: {
          srcTarget: "local",
          srcUser: null,
          srcDir: "/local",
          dstTarget: "studio-mac",
          dstUser: "alice",
          dstDir: "/dst",
          names: ["a.txt"],
          replace: false,
        },
        created: 1,
      },
    ];
    fireEvent.click(screen.getByRole("button", { name: "Copy →" }));
    await waitFor(() => expect(screen.getByTestId("queue-row-10")).toBeTruthy());
    expect(mockApi.browserLs.mock.calls.length).toBe(lsBeforePreflight);

    // Job 11 fails with kind: "exists" AND destinationChanged: true -> MUST refresh & preserve keep.txt mark!
    jobsState = [
      ...jobsState,
      {
        id: 11,
        state: "failed",
        label: "2 items → /dst @ studio-mac",
        pct: 50,
        rate: "",
        file: "",
        skipped: 0,
        error: "b.txt exists",
        kind: "exists",
        names: ["b.txt"],
        destinationChanged: true,
        request: {
          srcTarget: "local",
          srcUser: null,
          srcDir: "/local",
          dstTarget: "studio-mac",
          dstUser: "alice",
          dstDir: "/dst",
          names: ["a.txt", "b.txt"],
          replace: false,
        },
        created: 2,
      },
    ];
    fireEvent.click(screen.getByRole("button", { name: "Copy →" }));
    await waitFor(() => expect(within(rightPane).getByText("a.txt")).toBeTruthy());
    expect(within(rightPane).getByText(/1 marked/i)).toBeTruthy();
  });

  it("re-seeds right pane on explicit seedSelectionRevision bump and ignores non-browsable peers (#16, #38)", async () => {
    mockApi.browserLs.mockImplementation((target: string) =>
      Promise.resolve(listing(`/${target}`, [`${target}-file.txt`], target === "local" ? "" : "alice")),
    );

    const seedA = { id: "p-studio", hostname: "studio-mac", dns_name: "studio-mac.ts.net.", ips: ["100.64.0.2"] };
    const seedPhone = { id: "p-iphone", hostname: "iphone", dns_name: "iphone.ts.net.", ips: ["100.64.0.9"] };

    const { rerender } = render(<TwoPaneView seedPeer={seedPhone} seedSelectionRevision={1} />);
    const rightPane = document.querySelectorAll(".file-pane")[1] as HTMLElement;
    await waitFor(() => expect(within(rightPane).getByText("local-file.txt")).toBeTruthy());

    // Eligible peer seeds right pane.
    rerender(<TwoPaneView seedPeer={seedA} seedSelectionRevision={2} />);
    await waitFor(() => expect(within(rightPane).getByText("studio-mac-file.txt")).toBeTruthy());

    // User switches right pane to linux-box manually (portaled listbox).
    fireEvent.click(rightPane.querySelector(".machine-picker-button") as HTMLButtonElement);
    const menu = document.querySelector<HTMLElement>('.machine-menu[data-pane-id="right"]')!;
    fireEvent.click(within(menu).getByRole("option", { name: /linux-box/i }));
    await waitFor(() => expect(within(rightPane).getByText("linux-box-file.txt")).toBeTruthy());

    // Re-selecting the SAME peer with a new revision re-seeds right pane to studio-mac.
    rerender(<TwoPaneView seedPeer={seedA} seedSelectionRevision={3} />);
    await waitFor(() => expect(within(rightPane).getByText("studio-mac-file.txt")).toBeTruthy());
  });
});

describe("useBrowserTransfers & useBrowserHosts resilience (#35, #36, #37, #48)", () => {
  it("guards terminal jobs against stale resyncs/progress, surfaces cancel errors, and polls when listenCopy rejects", async () => {
    const staleSnap = deferred<CopyJobSnapshot[]>();
    let snapCall = 0;
    const baseReq = {
      srcTarget: "local",
      srcUser: null,
      srcDir: "/a",
      dstTarget: "studio-mac",
      dstUser: "alice",
      dstDir: "/b",
      names: ["f.txt"],
      replace: false,
    };
    const runningJob: CopyJobSnapshot = {
      id: 1,
      state: "running",
      label: "f.txt",
      pct: 20,
      rate: "1MB/s",
      file: "f.txt",
      skipped: 0,
      request: baseReq,
      created: 1,
    };
    const doneJob: CopyJobSnapshot = { ...runningJob, state: "done", pct: 100, destinationChanged: true };

    mockApi.browserCopyJobs.mockImplementation(() => {
      snapCall += 1;
      if (snapCall === 1) return staleSnap.promise;
      return Promise.resolve([doneJob]);
    });
    mockApi.browserCancelCopy.mockRejectedValueOnce(new Error("daemon busy"));

    function TransfersHarness() {
      const t = useBrowserTransfers();
      return (
        <div>
          <div data-testid="jobs">{JSON.stringify(t.jobs.map((j) => ({ id: j.id, state: j.state, pct: j.pct })))}</div>
          <div data-testid="cancel-errs">{JSON.stringify(t.cancelErrors)}</div>
          <div data-testid="live-err">{t.liveError ?? ""}</div>
          <button onClick={() => void t.resync()}>Resync</button>
          <button onClick={() => void t.cancel(1)}>Cancel1</button>
        </div>
      );
    }

    render(<TransfersHarness />);
    // Trigger second resync that resolves with terminal `done` BEFORE first resync resolves with `running`.
    fireEvent.click(screen.getByRole("button", { name: "Resync" }));
    await waitFor(() => expect(screen.getByTestId("jobs").textContent).toContain('"state":"done"'));

    // Old stale snapshot and late progress event must NOT revert `done` back to `running`.
    await act(async () => {
      staleSnap.resolve([runningJob]);
      await staleSnap.promise;
      copyListener?.({ jobId: 1, event: "progress", pct: 35, rate: "2MB/s", file: "f.txt" });
    });
    expect(screen.getByTestId("jobs").textContent).toContain('"state":"done"');

    // Cancel failure records per-job cancelError.
    fireEvent.click(screen.getByRole("button", { name: "Cancel1" }));
    await waitFor(() => expect(screen.getByTestId("cancel-errs").textContent).toContain("daemon busy"));
    cleanup();

    // listenCopy rejection sets liveError and degrades gracefully.
    mockApi.listenCopy.mockRejectedValueOnce(new Error("event channel broken"));
    render(<TransfersHarness />);
    await waitFor(() => {
      expect(screen.getByTestId("live-err").textContent).toContain("event channel broken");
    });
  });

  it("prevents stale browserConfig reads from reverting a newer setUser mutation and commits peers independently (#37)", async () => {
    const delayedConfig = deferred<{ hosts: Record<string, { user: string | null }>; last: string }>();
    mockApi.browserConfig.mockReturnValueOnce(delayedConfig.promise);
    mockApi.browserPeers.mockResolvedValueOnce(peers);

    function HostsHarness() {
      const h = useBrowserHosts();
      return (
        <div>
          <div data-testid="peers">{h.peers.length}</div>
          <div data-testid="user">{h.userFor("studio-mac") ?? ""}</div>
          <button onClick={() => void h.setUser("studio-mac", "newuser")}>SaveUser</button>
        </div>
      );
    }

    render(<HostsHarness />);
    // Peers commit immediately even while browserConfig is still pending.
    await waitFor(() => expect(screen.getByTestId("peers").textContent).toBe(String(peers.length)));

    // Save a new user while the old config read is still in flight.
    fireEvent.click(screen.getByRole("button", { name: "SaveUser" }));
    await waitFor(() => expect(screen.getByTestId("user").textContent).toBe("newuser"));

    // Delayed pre-mutation config read resolves with old user -> must be ignored!
    await act(async () => {
      delayedConfig.resolve({ hosts: { "studio-mac": { user: "staleuser" } }, last: "" });
      await delayedConfig.promise;
    });
    expect(screen.getByTestId("user").textContent).toBe("newuser");
  });

  it("u4_audit_bug22: copy and Replace completion keep newer source marks when selection or folder changed mid-flight", async () => {
    const copyDef = deferred<number>();
    const replaceDef = deferred<number>();
    mockApi.browserConfig.mockResolvedValue({
      hosts: { "studio-mac": { user: "alice" } },
      last: "studio-mac",
    });
    mockApi.browserLs.mockImplementation((target: string, p: string) => {
      if (target === "local") {
        if (p === "/local/sub") {
          return Promise.resolve(listing("/local/sub", ["x.txt", "y.txt"], ""));
        }
        return Promise.resolve(listing("/local", ["a.txt", "b.txt", "c.txt"], ""));
      }
      return Promise.resolve(listing("/dst", ["a.txt"], "alice"));
    });
    mockApi.browserCopy
      .mockReturnValueOnce(copyDef.promise)
      .mockReturnValueOnce(replaceDef.promise);

    let jobsState: CopyJobSnapshot[] = [];
    mockApi.browserCopyJobs.mockImplementation(() => Promise.resolve(jobsState));

    render(<TwoPaneView />);
    const leftPane = document.querySelectorAll(".file-pane")[0] as HTMLElement;
    const rightPane = document.querySelectorAll(".file-pane")[1] as HTMLElement;
    await waitFor(() => expect(within(leftPane).getByText("b.txt")).toBeTruthy());
    await waitFor(() => expect(within(rightPane).getByText("a.txt")).toBeTruthy());

    // 1. Mark a.txt and start Copy; while browserCopy is pending, user marks b.txt!
    const leftList = leftPane.querySelector(".pane-list") as HTMLElement;
    fireEvent.click(within(leftPane).getByText("a.txt"));
    fireEvent.keyDown(leftList, { key: " " }); // marks a.txt, advances cursor to b.txt
    expect(within(leftPane).getByText(/1 marked/i)).toBeTruthy();

    fireEvent.keyDown(leftList, { key: "c" }); // starts copyDef
    expect(mockApi.browserCopy).toHaveBeenCalledTimes(1);

    // User changes selection before startCopy resolves -> marks b.txt as well (2 marked).
    fireEvent.keyDown(leftList, { key: " " });
    expect(within(leftPane).getByText(/2 marked/i)).toBeTruthy();

    // Now startCopy resolves -> MUST NOT wipe the newer selection!
    await act(async () => {
      copyDef.resolve(101);
      await copyDef.promise;
    });
    expect(within(leftPane).getByText(/2 marked/i)).toBeTruthy();

    // 2. Same protection for Replace: failed job with conflict opens Replace dialog.
    jobsState = [
      {
        id: 101,
        state: "failed",
        label: "a.txt → /dst @ studio-mac",
        pct: 0,
        rate: "",
        file: "",
        skipped: 0,
        error: "exists",
        kind: "exists",
        names: ["a.txt"],
        destinationChanged: false,
        request: {
          srcTarget: "local",
          srcUser: null,
          srcDir: "/local",
          dstTarget: "studio-mac",
          dstUser: "alice",
          dstDir: "/dst",
          names: ["a.txt"],
          replace: false,
        },
        created: 1,
      },
    ];
    // Trigger jobs refresh via browser-copy event so Replace button renders.
    act(() => {
      copyListener?.({
        jobId: 101,
        rev: 1,
        event: "done",
        ok: false,
        error: "exists",
        kind: "exists",
        names: ["a.txt"],
        destinationChanged: false,
      });
    });
    const replaceBtn = await screen.findByRole("button", { name: /^Replace$/i });
    fireEvent.click(replaceBtn);
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: /^Replace$/i }));
    expect(mockApi.browserCopy).toHaveBeenCalledTimes(2);

    // User marks c.txt while replaceDef is pending -> 3 marked.
    fireEvent.keyDown(leftList, { key: " " });
    expect(within(leftPane).getByText(/3 marked/i)).toBeTruthy();

    await act(async () => {
      replaceDef.resolve(102);
      await replaceDef.promise;
    });
    // Newer marks MUST survive Replace completion!
    expect(within(leftPane).getByText(/3 marked/i)).toBeTruthy();
  });
});
