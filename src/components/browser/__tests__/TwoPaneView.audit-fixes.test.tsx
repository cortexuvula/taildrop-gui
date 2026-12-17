// @vitest-environment jsdom
/**
 * Focused regression tests for verified Two-Pane File Browser UI bugs:
 * #17, #45, #47, #48, #50, #51, #52, #67, #68, #69.
 */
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
import { ConfirmDialog } from "../dialogs";
import type { BrowserEntry, BrowserListing, BrowserPeer } from "../../../types/browser";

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
  return { name, type, link: false, size: 100, mtime: 1700000000, perm: 0o644 };
}

function listing(path: string, entries: BrowserEntry[], user = "", home = path): BrowserListing {
  return { path, entries, skipped: 0, truncated: false, user, home };
}

const peers: BrowserPeer[] = [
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

beforeEach(() => {
  HTMLElement.prototype.scrollIntoView = vi.fn();
  for (const fn of Object.values(mockApi)) fn.mockReset();
  mockApi.browserPeers.mockResolvedValue(peers);
  mockApi.browserConfig.mockResolvedValue({ hosts: {}, last: "" });
  mockApi.browserSetUser.mockResolvedValue(undefined);
  mockApi.browserSetLast.mockResolvedValue(undefined);
  mockApi.browserCopyJobs.mockResolvedValue([]);
  mockApi.browserProbe.mockResolvedValue({
    system: "linux",
    posix: true,
    home: "/home/alice",
    flavor: "openssh",
    user: "alice",
    extensions: {},
    winAgent: false,
  });
  mockApi.listenCopy.mockResolvedValue(() => {});
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("TwoPaneView verified audit bug fixes", () => {
  it("#17: account switch loads '', ErrorPane shows Change user on denied, and errored path bar / ~ never reuse stale home", async () => {
    mockApi.browserConfig.mockResolvedValue({ hosts: { "linux-box": { user: "alice" } }, last: "linux-box" });
    mockApi.browserLs.mockImplementation((target: string, p: string, u: string | null) => {
      if (target === "local") return Promise.resolve(listing("/Users/me", [entry("local.txt")], "", "/Users/me"));
      if (p === "/secret") return Promise.reject({ message: "permission denied", kind: "denied" });
      if (u === "bob") {
        if (p === "/home/alice") return Promise.reject({ message: "permission denied", kind: "denied" });
        return Promise.resolve(listing("/home/bob", [entry("bob.txt")], "bob", "/home/bob"));
      }
      return Promise.resolve(listing(p || "/home/alice", [entry("alice.txt")], "alice", "/home/alice"));
    });

    render(<TwoPaneView />);
    const rightPane = screen.getByTestId("pane-right");
    await within(rightPane).findByText("alice.txt");

    // 1. Switch user alice -> bob: MUST load "" (resolving /home/bob), NOT /home/alice!
    fireEvent.click(rightPane.querySelector(".machine-picker-button") as HTMLButtonElement);
    const popover = document.querySelector<HTMLElement>('.machine-popover[data-pane-id="right"]')!;
    fireEvent.click(within(popover).getByRole("button", { name: /Change user/i }));
    const dlg = await screen.findByRole("dialog");
    fireEvent.change(within(dlg).getByRole("textbox"), { target: { value: "bob" } });
    fireEvent.click(within(dlg).getByRole("button", { name: "Save" }));

    await within(rightPane).findByText("bob.txt");
    expect(mockApi.browserLs).toHaveBeenCalledWith("linux-box", "", "bob");

    // 2. Navigate to a denied folder -> ErrorPane MUST expose "Change user", and entering "~" in path bar sends "".
    fireEvent.click(rightPane.querySelector(".path-display") as HTMLButtonElement);
    const pathInput = within(rightPane).getByLabelText("Folder path");
    fireEvent.change(pathInput, { target: { value: "/secret" } });
    fireEvent.keyDown(pathInput, { key: "Enter" });

    const alert = await within(rightPane).findByRole("alert");
    expect(alert.getAttribute("data-kind")).toBe("denied");
    expect(within(alert).getByRole("button", { name: "Change user" })).toBeTruthy();

    // Entering "~" in the path bar while errored must NOT expand to stale /home/bob (sends "").
    mockApi.browserLs.mockClear();
    fireEvent.click(rightPane.querySelector(".path-display") as HTMLButtonElement);
    const pathInput2 = within(rightPane).getByLabelText("Folder path");
    fireEvent.change(pathInput2, { target: { value: "~" } });
    fireEvent.keyDown(pathInput2, { key: "Enter" });
    await within(rightPane).findByText("bob.txt");
    expect(mockApi.browserLs).toHaveBeenCalledWith("linux-box", "", "bob");
  });

  it("#45: mkdir, rename, delete, and partial-delete error all refresh the opposite pane showing the same folder", async () => {
    let entries = [entry("a.txt"), entry("b.txt")];
    mockApi.browserLs.mockImplementation(() => Promise.resolve(listing("/shared", [...entries], "", "/shared")));
    mockApi.browserMkdir.mockImplementation(async () => {
      entries = [...entries, entry("created", "dir")];
    });
    mockApi.browserRename.mockImplementation(async () => {
      entries = entries.map((e) => (e.name === "a.txt" ? entry("renamed.txt") : e));
    });
    mockApi.browserDelete
      .mockImplementationOnce(async () => {
        entries = entries.filter((e) => e.name !== "renamed.txt");
        return { trashed: true, done: 1 };
      })
      .mockImplementationOnce(async () => {
        // Simulate partial delete before error.
        entries = entries.filter((e) => e.name !== "b.txt");
        throw { message: "partial failure", kind: "denied" };
      });

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    const rightPane = screen.getByTestId("pane-right");
    await within(leftPane).findByText("a.txt");
    await within(rightPane).findByText("a.txt");

    // 1. mkdir in left -> right updates with "created"
    fireEvent.click(within(leftPane).getByRole("button", { name: "New folder" }));
    const mkdirDlg = await screen.findByRole("dialog");
    fireEvent.change(within(mkdirDlg).getByRole("textbox"), { target: { value: "created" } });
    fireEvent.click(within(mkdirDlg).getByRole("button", { name: "Create" }));
    await within(rightPane).findByText("created");

    // 2. rename a.txt -> renamed.txt in left -> right updates with "renamed.txt"
    fireEvent.click(within(leftPane).getByText("a.txt"));
    fireEvent.click(within(leftPane).getByRole("button", { name: "Rename" }));
    const renameDlg = await screen.findByRole("dialog");
    fireEvent.change(within(renameDlg).getByRole("textbox"), { target: { value: "renamed.txt" } });
    fireEvent.click(within(renameDlg).getByRole("button", { name: "Rename" }));
    await within(rightPane).findByText("renamed.txt");

    // 3. delete renamed.txt in left -> right removes "renamed.txt"
    fireEvent.click(within(leftPane).getByText("renamed.txt"));
    fireEvent.click(within(leftPane).getByRole("button", { name: "Delete" }));
    const delDlg = await screen.findByRole("dialog");
    fireEvent.click(within(delDlg).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(within(rightPane).queryByText("renamed.txt")).toBeNull());

    // 4. partial delete failure on b.txt in left -> right still refreshes and removes "b.txt"
    fireEvent.click(within(leftPane).getByText("b.txt"));
    fireEvent.click(within(leftPane).getByRole("button", { name: "Delete" }));
    const delDlg2 = await screen.findByRole("dialog");
    fireEvent.click(within(delDlg2).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(within(rightPane).queryByText("b.txt")).toBeNull());
  });

  it("#47: focus stays inside pane across ErrorPane entry/recovery, F6/r stay alive, and ErrorPane buttons disable while loading", async () => {
    const retryDef = deferred<BrowserListing>();
    let failCount = 0;
    mockApi.browserLs.mockImplementation((_t: string, p: string) => {
      if (p === "/ok/bad") {
        failCount += 1;
        if (failCount === 1) return Promise.reject({ message: "cannot read", kind: "denied" });
        return retryDef.promise;
      }
      return Promise.resolve(listing("/ok", [entry("bad", "dir"), entry("good.txt")], "", "/ok"));
    });

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    const rightPane = screen.getByTestId("pane-right");
    await within(leftPane).findByText("good.txt");

    // Focus left's list and open "bad" (fails -> ErrorPane mounts, .pane-list unmounts).
    const leftList = leftPane.querySelector(".pane-list") as HTMLElement;
    leftList.focus();
    fireEvent.click(within(leftPane).getByText("bad"), { detail: 2 });

    const err = await within(leftPane).findByRole("alert");
    // Focus MUST land on leftPane (NOT document.body) so keyboard shortcuts stay alive!
    expect(document.activeElement).toBe(leftPane);

    // F6 still switches to right pane from errored left pane, and F6 back returns to left pane.
    fireEvent.keyDown(leftPane, { key: "F6" });
    expect(rightPane.getAttribute("data-active")).toBe("true");
    fireEvent.keyDown(document.activeElement!, { key: "F6" });
    expect(leftPane.getAttribute("data-active")).toBe("true");
    expect(document.activeElement).toBe(leftPane);

    // Click Retry -> ErrorPane buttons MUST become disabled while loading, and focus must not drop to body.
    const retryBtn = within(err).getByRole("button", { name: "Retry" }) as HTMLButtonElement;
    const returnBtn = within(err).getByRole("button", { name: "Return to previous folder" }) as HTMLButtonElement;
    fireEvent.click(retryBtn);
    await waitFor(() => {
      expect(retryBtn.disabled).toBe(true);
      expect(returnBtn.disabled).toBe(true);
    });
    expect(document.activeElement).not.toBe(document.body);

    // Resolve retry -> .pane-list remounts and receives focus automatically!
    await act(async () => {
      retryDef.resolve(listing("/bad", [entry("recovered.txt")], "", "/ok"));
      await retryDef.promise;
    });
    await within(leftPane).findByText("recovered.txt");
    expect(document.activeElement).toBe(leftPane.querySelector(".pane-list"));
  });

  it("#48: clicking outside an open MachinePicker into the other pane closes it without stealing activePane/focus back", async () => {
    mockApi.browserLs.mockResolvedValue(listing("/ok", [entry("file.txt")], "", "/ok"));
    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    const rightPane = screen.getByTestId("pane-right");
    await within(leftPane).findByText("file.txt");

    // Open Left's MachinePicker.
    const leftTrigger = leftPane.querySelector(".machine-picker-button") as HTMLButtonElement;
    fireEvent.click(leftTrigger);
    expect(document.querySelector('.machine-popover[data-pane-id="left"]')).toBeTruthy();

    // Click inside Right pane (mousedown + focus): picker closes and Right becomes active without snapping back to Left!
    const rightList = rightPane.querySelector(".pane-list") as HTMLElement;
    fireEvent.mouseDown(rightList);
    rightList.focus();

    expect(document.querySelector('.machine-popover[data-pane-id="left"]')).toBeNull();
    expect(rightPane.getAttribute("data-active")).toBe("true");
    expect(leftPane.getAttribute("data-active")).toBe("false");
    expect(document.activeElement).toBe(rightList);
  });

  it("#50: path bar input is not overwritten when an earlier in-flight load() completes", async () => {
    const slowNav = deferred<BrowserListing>();
    mockApi.browserLs.mockImplementation((_t: string, p: string) => {
      if (p === "/ok/slow") return slowNav.promise;
      return Promise.resolve(listing("/ok", [entry("slow", "dir"), entry("a.txt")], "", "/ok"));
    });

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    await within(leftPane).findByText("a.txt");

    // Start slow navigation into /ok/slow.
    fireEvent.click(within(leftPane).getByText("slow"), { detail: 2 });

    // While /ok/slow is in flight, open path bar and start typing a custom path.
    fireEvent.click(leftPane.querySelector(".path-display") as HTMLButtonElement);
    const input = within(leftPane).getByLabelText("Folder path") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "/my/custom/draft" } });
    expect(input.value).toBe("/my/custom/draft");

    // Earlier /ok/slow finishes -> MUST NOT overwrite pathDraft!
    await act(async () => {
      slowNav.resolve(listing("/ok/slow", [entry("inside.txt")], "", "/ok"));
      await slowNav.promise;
    });
    expect(input.value).toBe("/my/custom/draft");
  });

  it("#51: ConfirmDialog ignores y/n when Ctrl, Meta, or Alt modifiers are held", () => {
    const onConfirm = vi.fn();
    const onClose = vi.fn();
    render(
      <ConfirmDialog
        title="Delete 1 item?"
        body="Permanent delete"
        confirmLabel="Delete"
        danger
        onConfirm={onConfirm}
        onClose={onClose}
      />,
    );
    const overlay = screen.getByRole("dialog");

    for (const mod of [{ ctrlKey: true }, { metaKey: true }, { altKey: true }]) {
      fireEvent.keyDown(overlay, { key: "y", ...mod });
      fireEvent.keyDown(overlay, { key: "Y", ...mod });
      fireEvent.keyDown(overlay, { key: "n", ...mod });
      fireEvent.keyDown(overlay, { key: "N", ...mod });
    }
    expect(onConfirm).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    // Unmodified y and n still work.
    fireEvent.keyDown(overlay, { key: "y" });
    expect(onConfirm).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(overlay, { key: "n" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("#52: Retry button on a failed pane uses newly saved account instead of stale failedRequest.user", async () => {
    mockApi.browserConfig.mockResolvedValue({ hosts: { "linux-box": { user: "wrong" } }, last: "linux-box" });
    mockApi.browserLs.mockImplementation((target: string, p: string, u: string | null) => {
      if (target === "local") return Promise.resolve(listing("/local", [entry("l.txt")], "", "/local"));
      if (u !== "rightuser") return Promise.reject({ message: "bad user", kind: "auth" });
      return Promise.resolve(listing(p || "/home/rightuser", [entry("ok.txt")], "rightuser", "/home/rightuser"));
    });

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    const rightPane = screen.getByTestId("pane-right");

    // Switch Left to linux-box too so BOTH panes fail auth with "wrong".
    await within(rightPane).findByRole("alert");
    fireEvent.click(leftPane.querySelector(".machine-picker-button") as HTMLButtonElement);
    const leftMenu = document.querySelector<HTMLElement>('.machine-menu[data-pane-id="left"]')!;
    fireEvent.click(within(leftMenu).getByRole("option", { name: /linux-box/i }));
    await within(leftPane).findByRole("alert");

    // Fix account on Right pane via Change user -> saves "rightuser" in host config.
    fireEvent.click(within(rightPane).getByRole("button", { name: "Change user" }));
    const dlg = await screen.findByRole("dialog");
    fireEvent.change(within(dlg).getByRole("textbox"), { target: { value: "rightuser" } });
    fireEvent.click(within(dlg).getByRole("button", { name: "Save" }));
    await within(rightPane).findByText("ok.txt");

    // Click Retry on Left pane -> MUST use updated "rightuser", NOT stale "wrong"!
    fireEvent.click(within(leftPane).getByRole("button", { name: "Retry" }));
    await within(leftPane).findByText("ok.txt");
  });

  it("#67: delete completion preserves newer marks placed while browser_delete was in flight", async () => {
    const deleteDef = deferred<{ trashed: boolean; done: number }>();
    let items = [entry("a.txt"), entry("b.txt"), entry("c.txt")];
    mockApi.browserLs.mockImplementation(() => Promise.resolve(listing("/work", [...items], "", "/work")));
    mockApi.browserDelete.mockReturnValue(deleteDef.promise);

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    await within(leftPane).findByText("c.txt");
    const leftList = leftPane.querySelector(".pane-list") as HTMLElement;

    // Mark a.txt and start Delete.
    fireEvent.click(within(leftPane).getByText("a.txt"));
    fireEvent.keyDown(leftList, { key: " " }); // marks a.txt, advances cursor to b.txt
    expect(within(leftPane).getByText(/1 marked/i)).toBeTruthy();

    fireEvent.keyDown(leftList, { key: "D" });
    const dlg = await screen.findByRole("dialog");
    fireEvent.click(within(dlg).getByRole("button", { name: "Delete" }));
    expect(mockApi.browserDelete).toHaveBeenCalledTimes(1);

    // While delete is in flight, mark b.txt!
    leftList.focus();
    fireEvent.keyDown(leftList, { key: " " }); // marks b.txt -> 2 marked (a.txt, b.txt)
    expect(within(leftPane).getByText(/2 marked/i)).toBeTruthy();

    // Delete completes removing a.txt from disk -> a.txt is pruned, newer mark b.txt MUST survive!
    items = [entry("b.txt"), entry("c.txt")];
    await act(async () => {
      deleteDef.resolve({ trashed: true, done: 1 });
      await deleteDef.promise;
    });
    await waitFor(() => expect(within(leftPane).queryByText("a.txt")).toBeNull());
    expect(within(leftPane).getByText(/1 marked/i)).toBeTruthy();
    expect(leftPane.querySelector('.pane-row[data-name="b.txt"]')?.classList.contains("marked")).toBe(true);
  });

  it("#68: .path-display wraps path text in <bdi dir='ltr'> to keep leading slash on the left", async () => {
    mockApi.browserLs.mockResolvedValue(listing("/Users/alice/docs", [entry("a.txt")], "", "/Users/alice"));
    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    await within(leftPane).findByText("a.txt");

    const bdi = leftPane.querySelector(".path-display bdi");
    expect(bdi).toBeTruthy();
    expect(bdi?.getAttribute("dir")).toBe("ltr");
    expect(bdi?.textContent).toBe("/Users/alice/docs");
  });

  it("#69: pressing n/R/D/c while a pane is loading shows loading notice, never Windows capability error", async () => {
    const slowRight = deferred<BrowserListing>();
    const slowLeft = deferred<BrowserListing>();
    let leftCalls = 0;
    mockApi.browserLs.mockImplementation((_t: string, p: string) => {
      if (p === "/local/slow-left") return slowLeft.promise;
      if (p === "/local/slow-right") return slowRight.promise;
      leftCalls += 1;
      return Promise.resolve(
        listing("/local", [entry("slow-left", "dir"), entry("slow-right", "dir"), entry("a.txt")], "", "/local"),
      );
    });

    render(<TwoPaneView />);
    const leftPane = screen.getByTestId("pane-left");
    const rightPane = screen.getByTestId("pane-right");
    await within(leftPane).findByText("a.txt");
    await within(rightPane).findByText("a.txt");
    expect(leftCalls).toBeGreaterThanOrEqual(2);

    // Put right pane into loading state, keep left ready with a.txt selected, press 'c' -> loading notice!
    fireEvent.click(within(rightPane).getByText("slow-right"), { detail: 2 });
    const leftList = leftPane.querySelector(".pane-list") as HTMLElement;
    fireEvent.click(within(leftPane).getByText("a.txt"));
    leftList.focus();
    fireEvent.keyDown(leftList, { key: "c" });
    expect(screen.getByRole("status").textContent).toBe("Wait for the folder to finish loading");
    expect(screen.getByRole("status").textContent).not.toMatch(/browse and pull only/i);

    // Put left pane into loading state and press n, R, D -> loading notice (never capability notice)!
    fireEvent.click(within(leftPane).getByText("slow-left"), { detail: 2 });
    for (const k of ["n", "R", "D"]) {
      fireEvent.keyDown(leftList, { key: k });
      expect(screen.getByRole("status").textContent).toBe("Wait for the folder to finish loading");
      expect(screen.getByRole("status").textContent).not.toMatch(/browse and pull only/i);
    }
  });
});
