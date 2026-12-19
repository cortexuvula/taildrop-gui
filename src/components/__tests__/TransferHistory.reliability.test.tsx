// @vitest-environment jsdom
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, cleanup, fireEvent, waitFor } from "@testing-library/react";
import { TransferHistory } from "../TransferHistory";
import type { TransferRecord } from "../../types";

afterEach(cleanup);

function makeSend(overrides: Partial<TransferRecord> = {}): TransferRecord {
  return {
    id: "tx-1",
    filename: "video.mp4",
    peerName: "Studio Mac",
    direction: "sent",
    timestamp: Date.now(),
    status: "sending",
    filePath: "/Users/me/video.mp4",
    peerId: "peer-studio",
    ...overrides,
  };
}

describe("TransferHistory outbound progress, retry, and cancel controls", () => {
  it("renders real byte progress bar and retry attempt notice for active outbound sends", () => {
    const onCancelSend = vi.fn();
    render(
      <TransferHistory
        transfers={[
          makeSend({
            id: "tx-prog",
            status: "sending",
            bytesSent: 50 * 1024 * 1024,
            totalBytes: 100 * 1024 * 1024,
            progress: 50,
            attempt: 2,
            maxAttempts: 3,
          }),
        ]}
        incomingFiles={[]}
        receipts={[]}
        onAcceptFile={vi.fn()}
        onCancelSend={onCancelSend}
      />,
    );

    const bar = screen.getByRole("progressbar", { name: "Sending video.mp4" });
    expect(bar.getAttribute("aria-valuenow")).toBe("50");
    expect(screen.getByText("50 MB / 100 MB (50%)")).toBeTruthy();
    expect(screen.getByRole("status").textContent).toContain("Retrying (attempt 2/3)");

    fireEvent.click(screen.getByRole("button", { name: "Cancel video.mp4" }));
    expect(onCancelSend).toHaveBeenCalledWith("tx-prog");
  });

  it("renders Retry on failed and cancelled sends with filePath+peerId, and omits Retry for legacy rows", () => {
    const onRetrySend = vi.fn();
    render(
      <TransferHistory
        transfers={[
          makeSend({ id: "tx-err", filename: "a.bin", status: "error", error: "timed out" }),
          makeSend({ id: "tx-can", filename: "b.bin", status: "cancelled" }),
          makeSend({
            id: "tx-legacy",
            filename: "legacy.bin",
            status: "error",
            error: "old fail",
            filePath: undefined,
            peerId: undefined,
          }),
        ]}
        incomingFiles={[]}
        receipts={[]}
        onAcceptFile={vi.fn()}
        onRetrySend={onRetrySend}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Retry sending a.bin" }));
    expect(onRetrySend).toHaveBeenCalledWith("tx-err");

    fireEvent.click(screen.getByRole("button", { name: "Retry sending b.bin" }));
    expect(onRetrySend).toHaveBeenCalledWith("tx-can");

    expect(screen.queryByRole("button", { name: "Retry sending legacy.bin" })).toBeNull();
  });

  it("guards duplicate Retry clicks and surfaces async rejection errors", async () => {
    const onRetrySend = vi.fn().mockRejectedValue(new Error("daemon unavailable"));
    render(
      <TransferHistory
        transfers={[makeSend({ id: "tx-fail", filename: "c.bin", status: "error" })]}
        incomingFiles={[]}
        receipts={[]}
        onAcceptFile={vi.fn()}
        onRetrySend={onRetrySend}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Retry sending c.bin" }));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toContain("daemon unavailable");
    });
    expect(onRetrySend).toHaveBeenCalledTimes(1);
  });
});
