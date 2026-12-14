// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, cleanup } from "@testing-library/react";

const mockOpen = vi.fn();
vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: (...args: unknown[]) => mockOpen(...args),
}));
vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({ onDragDropEvent: async () => () => {} }),
}));

import { DropZone } from "../DropZone";
import { ToastProvider } from "../ToastProvider";
import { logger } from "../../lib/logger";
import type { Peer } from "../../types";

const onlinePeer: Peer = {
  id: "peer-1",
  public_key: "pk",
  hostname: "studio-mac",
  dns_name: "studio-mac.tail.ts.net.",
  display_name: "Studio Mac",
  machine_name: "studio-mac",
  os: "macos",
  ips: ["100.64.0.2"],
  online: true,
  is_self: false,
  is_exit_node: false,
};

beforeEach(() => {
  mockOpen.mockReset();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("DropZone file picker error handling", () => {
  it("catches dialog open rejections, logs a warning, and surfaces an error toast", async () => {
    mockOpen.mockRejectedValueOnce(new Error("portal unavailable"));
    const warnSpy = vi.spyOn(logger, "warn").mockImplementation(() => {});
    const onSendFiles = vi.fn();

    render(
      <ToastProvider>
        <DropZone selectedPeer={onlinePeer} onSendFiles={onSendFiles} peers={[onlinePeer]} />
      </ToastProvider>,
    );

    const dropzone = screen.getByRole("button", { name: /Drop files here/i });
    fireEvent.click(dropzone);

    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toContain("Couldn't open file picker");
      expect(screen.getByRole("alert").textContent).toContain("portal unavailable");
    });
    expect(warnSpy).toHaveBeenCalledWith("DropZone", "file picker failed:", "portal unavailable");
    expect(onSendFiles).not.toHaveBeenCalled();
  });

  it("handles keyboard Enter rejection cleanly without calling onSendFiles", async () => {
    mockOpen.mockRejectedValueOnce("dialog cancelled by system");
    const warnSpy = vi.spyOn(logger, "warn").mockImplementation(() => {});
    const onSendFiles = vi.fn();

    render(
      <ToastProvider>
        <DropZone selectedPeer={onlinePeer} onSendFiles={onSendFiles} peers={[onlinePeer]} />
      </ToastProvider>,
    );

    const dropzone = screen.getByRole("button", { name: /Drop files here/i });
    fireEvent.keyDown(dropzone, { key: "Enter" });

    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toContain("dialog cancelled by system");
    });
    expect(warnSpy).toHaveBeenCalledWith("DropZone", "file picker failed:", "dialog cancelled by system");
    expect(onSendFiles).not.toHaveBeenCalled();
  });

  it("forwards selected files to onSendFiles when open succeeds", async () => {
    mockOpen.mockResolvedValueOnce(["/tmp/report.pdf"]);
    const onSendFiles = vi.fn();

    render(
      <ToastProvider>
        <DropZone selectedPeer={onlinePeer} onSendFiles={onSendFiles} peers={[onlinePeer]} />
      </ToastProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: /Drop files here/i }));

    await waitFor(() => {
      expect(onSendFiles).toHaveBeenCalledWith(onlinePeer, ["/tmp/report.pdf"]);
    });
  });
});
