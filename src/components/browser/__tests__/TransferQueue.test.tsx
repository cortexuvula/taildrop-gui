// @vitest-environment jsdom
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, cleanup, fireEvent, act } from "@testing-library/react";
import { TransferQueue } from "../TransferQueue";
import type { CopyJobSnapshot } from "../../../types/browser";
import { LOCAL_TARGET } from "../../../types/browser";

afterEach(cleanup);

function makeJob(overrides: Partial<CopyJobSnapshot> = {}): CopyJobSnapshot {
  return {
    id: 1,
    state: "running",
    label: "report.pdf → /Downloads @ studio-mac",
    pct: 40,
    rate: "5 MB/s",
    file: "report.pdf",
    skipped: 0,
    request: {
      srcTarget: LOCAL_TARGET,
      srcUser: null,
      srcDir: "/Users/me",
      dstTarget: "studio-mac",
      dstUser: "alice",
      dstDir: "/Downloads",
      names: ["report.pdf"],
      replace: false,
    },
    created: 1,
    ...overrides,
  };
}

const nameFor = (target: string) => (target === LOCAL_TARGET ? "This computer" : target);

describe("TransferQueue label formatting", () => {
  it("renders source and destination ONCE when Rust job.label already includes destination", () => {
    render(
      <TransferQueue
        jobs={[makeJob()]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const row = screen.getByTestId("queue-row-1");
    const label = row.querySelector(".queue-label") as HTMLElement;
    expect(label.textContent).toBe("report.pdf → studio-mac:/Downloads");
    expect(label.getAttribute("title")).toBe("report.pdf → studio-mac:/Downloads");
    expect(label.textContent?.match(/→/g)).toHaveLength(1);
    expect(label.textContent?.match(/\/Downloads/g)).toHaveLength(1);
  });

  it("formats local multi-item copies with friendly local display name and no duplicate destination", () => {
    const job = makeJob({
      id: 2,
      label: "3 items → /Users/me/Downloads",
      request: {
        srcTarget: "studio-mac",
        srcUser: "alice",
        srcDir: "/srv",
        dstTarget: LOCAL_TARGET,
        dstUser: null,
        dstDir: "/Users/me/Downloads",
        names: ["a.txt", "b.txt", "c.txt"],
        replace: false,
      },
    });
    render(
      <TransferQueue
        jobs={[job]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const label = screen.getByTestId("queue-row-2").querySelector(".queue-label") as HTMLElement;
    expect(label.textContent).toBe("3 items → This computer:/Users/me/Downloads");
    expect(label.getAttribute("title")).toBe("3 items → This computer:/Users/me/Downloads");
  });

  it("works cleanly with short mock labels (e.g. e2e mock)", () => {
    const job = makeJob({
      id: 3,
      label: "notes.txt",
      request: {
        srcTarget: LOCAL_TARGET,
        srcUser: null,
        srcDir: "/",
        dstTarget: "studio-mac",
        dstUser: null,
        dstDir: "/",
        names: ["notes.txt"],
        replace: false,
      },
    });
    render(
      <TransferQueue
        jobs={[job]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const label = screen.getByTestId("queue-row-3").querySelector(".queue-label") as HTMLElement;
    expect(label.textContent).toBe("notes.txt → studio-mac:/");
  });

  it("preserves filenames that contain an arrow character without duplicating destination", () => {
    const job = makeJob({
      id: 4,
      label: "a → b.txt → /dst @ studio-mac",
      request: {
        srcTarget: LOCAL_TARGET,
        srcUser: null,
        srcDir: "/",
        dstTarget: "studio-mac",
        dstUser: null,
        dstDir: "/dst",
        names: ["a → b.txt"],
        replace: false,
      },
    });
    render(
      <TransferQueue
        jobs={[job]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const label = screen.getByTestId("queue-row-4").querySelector(".queue-label") as HTMLElement;
    expect(label.textContent).toBe("a → b.txt → studio-mac:/dst");
    expect(label.textContent?.match(/\/dst/g)).toHaveLength(1);
  });

  it("falls back to job.label without duplicating when request.names is empty", () => {
    const job = makeJob({
      id: 5,
      label: "0 items → /dst @ studio-mac",
      request: {
        srcTarget: LOCAL_TARGET,
        srcUser: null,
        srcDir: "/",
        dstTarget: "studio-mac",
        dstUser: null,
        dstDir: "/dst",
        names: [],
        replace: false,
      },
    });
    render(
      <TransferQueue
        jobs={[job]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const label = screen.getByTestId("queue-row-5").querySelector(".queue-label") as HTMLElement;
    expect(label.textContent).toBe("0 items → /dst @ studio-mac");
    expect(label.textContent?.match(/→/g)).toHaveLength(1);
  });
});

describe("TransferQueue reliability controls and badges", () => {
  it("renders Retry and Retry N failed buttons on failed/error/cancelled rows", () => {
    const onRetry = vi.fn();
    const failedJob = makeJob({
      id: 10,
      state: "failed",
      error: "2 items failed",
      failedItems: [
        { name: "a.bin", error: "denied" },
        { name: "b.bin", error: "timeout" },
      ],
    });
    const errorJob = makeJob({
      id: 11,
      state: "error",
      error: "network unreachable",
    });
    const cancelledJob = makeJob({
      id: 12,
      state: "cancelled",
    });

    render(
      <TransferQueue
        jobs={[failedJob, errorJob, cancelledJob]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
        onRetry={onRetry}
      />,
    );

    const retryFailedBtn = screen.getByRole("button", { name: "Retry 2 failed" });
    fireEvent.click(retryFailedBtn);
    expect(onRetry).toHaveBeenCalledWith(10, true);

    const retryButtons = screen.getAllByRole("button", { name: "Retry" });
    expect(retryButtons).toHaveLength(3);
    fireEvent.click(retryButtons[0]);
    expect(onRetry).toHaveBeenCalledWith(10, false);
    fireEvent.click(retryButtons[1]);
    expect(onRetry).toHaveBeenCalledWith(11, false);
    fireEvent.click(retryButtons[2]);
    expect(onRetry).toHaveBeenCalledWith(12, false);
  });

  it("renders Pause on running/queued jobs and Resume on paused jobs", () => {
    const onPause = vi.fn();
    const onResume = vi.fn();
    const runningJob = makeJob({ id: 20, state: "running", pct: 35 });
    const queuedJob = makeJob({ id: 21, state: "queued", pct: 0 });
    const pausedJob = makeJob({ id: 22, state: "paused", pct: 60 });

    render(
      <TransferQueue
        jobs={[runningJob, queuedJob, pausedJob]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
        onPause={onPause}
        onResume={onResume}
      />,
    );

    const pauseButtons = screen.getAllByRole("button", { name: "Pause" });
    expect(pauseButtons).toHaveLength(2);
    fireEvent.click(pauseButtons[0]);
    expect(onPause).toHaveBeenCalledWith(20);
    fireEvent.click(pauseButtons[1]);
    expect(onPause).toHaveBeenCalledWith(21);

    const resumeBtn = screen.getByRole("button", { name: "Resume" });
    fireEvent.click(resumeBtn);
    expect(onResume).toHaveBeenCalledWith(22);
    expect(screen.getByTestId("queue-row-22").textContent).toContain("Paused");
  });

  it("renders live backoff countdown and resumed byte offset when retrying", () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(new Date("2026-01-01T00:00:00.000Z"));
      const retryingJob = makeJob({
        id: 30,
        state: "retrying",
        pct: 42,
        attempt: 2,
        maxAttempts: 5,
        nextRetryAtMs: Date.now() + 5_000,
        resumedBytes: Math.round(4.2 * 1024 ** 3),
        totalBytes: 10 * 1024 ** 3,
      });

      render(
        <TransferQueue
          jobs={[retryingJob]}
          nameFor={nameFor}
          onCancel={vi.fn()}
          onReplace={vi.fn()}
          onDismiss={vi.fn()}
          onPause={vi.fn()}
        />,
      );

      const statusEl = screen.getByRole("status");
      expect(statusEl.textContent).toContain("Reconnecting…");
      expect(statusEl.textContent).toContain("attempt 2/5");
      expect(statusEl.textContent).toContain("in 5s");
      expect(statusEl.textContent).toContain("resuming at 4.2 GB / 10 GB");

      act(() => {
        vi.advanceTimersByTime(3_000);
      });
      expect(statusEl.textContent).toContain("in 2s");
    } finally {
      vi.useRealTimers();
    }
  });

  it("renders Verified and Resumed badges on completed jobs", () => {
    const verifiedJob = makeJob({
      id: 40,
      state: "done",
      pct: 100,
      verified: "end_to_end",
      resumedBytes: 5 * 1024 * 1024,
    });
    const transportOnlyJob = makeJob({
      id: 41,
      state: "done",
      pct: 100,
      verified: "transport_only",
    });

    render(
      <TransferQueue
        jobs={[verifiedJob, transportOnlyJob]}
        nameFor={nameFor}
        onCancel={vi.fn()}
        onReplace={vi.fn()}
        onDismiss={vi.fn()}
      />,
    );

    const row40 = screen.getByTestId("queue-row-40");
    expect(row40.textContent).toContain("Verified");
    expect(row40.textContent).toContain("Resumed (5 MB)");

    const row41 = screen.getByTestId("queue-row-41");
    expect(row41.textContent).not.toContain("Verified");
    expect(row41.textContent).not.toContain("Resumed");
  });
});
