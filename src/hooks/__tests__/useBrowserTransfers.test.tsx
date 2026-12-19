// @vitest-environment jsdom
/**
 * useBrowserTransfers — the Rust registry is the source of truth: progress
 * events patch rows in place, start/done events trigger a full resync, and
 * dismissed terminal rows stay hidden until they run again.
 */
import { describe, it, expect, vi, beforeEach } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useBrowserTransfers } from "../useBrowserTransfers";
import {
  isActiveJobState,
  isFailedJobState,
  sanitizeCopyEvent,
  sanitizeJobs,
} from "../../lib/browser/guards";
import type { CopyEvent, CopyJobSnapshot } from "../../types/browser";

const mockInvoke = vi.mocked(invoke);
const mockListen = vi.mocked(listen);

let eventCb: ((ev: { payload: unknown }) => void) | null = null;

function job(over: Partial<CopyJobSnapshot> = {}): CopyJobSnapshot {
  return {
    id: 1,
    state: "running",
    label: "a.txt",
    pct: 10,
    rate: "1 MB/s",
    file: "a.txt",
    skipped: 0,
    request: {
      srcTarget: "local",
      srcUser: null,
      srcDir: "/",
      dstTarget: "peer1",
      dstUser: null,
      dstDir: "/home/u",
      names: ["a.txt"],
      replace: false,
    },
    created: 1,
    ...over,
  };
}

beforeEach(() => {
  mockInvoke.mockReset();
  mockListen.mockReset();
  eventCb = null;
  mockListen.mockImplementation((async (_ev: string, cb: unknown) => {
    eventCb = cb as (ev: { payload: unknown }) => void;
    return () => {
      eventCb = null;
    };
  }) as unknown as typeof listen);
  mockInvoke.mockImplementation((async (cmd: string) => {
    if (cmd === "browser_copy_jobs") return [job()];
    if (cmd === "browser_copy") return 7;
    return null;
  }) as unknown as typeof invoke);
});

function emit(payload: CopyEvent) {
  expect(eventCb, "listener registered").not.toBeNull();
  act(() => {
    eventCb!({ payload });
  });
}

describe("useBrowserTransfers", () => {
  it("snapshots the registry on mount", async () => {
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    expect(result.current.jobs[0].id).toBe(1);
  });

  it("progress events patch the row in place (no refetch)", async () => {
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    const callsBefore = mockInvoke.mock.calls.length;
    emit({ jobId: 1, event: "progress", pct: 55, rate: "2 MB/s", file: "b.bin" });
    await waitFor(() => expect(result.current.jobs[0].pct).toBe(55));
    expect(result.current.jobs[0].rate).toBe("2 MB/s");
    expect(result.current.jobs[0].file).toBe("b.bin");
    expect(mockInvoke.mock.calls.length).toBe(callsBefore); // in-place, no resync
  });

  it("done events trigger a registry resync (self-heals missed events)", async () => {
    mockInvoke.mockImplementation((async (cmd: string) => {
      if (cmd === "browser_copy_jobs") return [job({ state: "done", pct: 100 })];
      return null;
    }) as unknown as typeof invoke);
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    emit({ jobId: 1, event: "done", ok: true, skipped: 0 });
    await waitFor(() => expect(result.current.jobs[0].state).toBe("done"));
  });

  it("ignores malformed events (sanitizer guard)", async () => {
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    emit({ jobId: "bad", event: "progress" } as unknown as CopyEvent);
    emit({ jobId: 1, event: "explode" } as unknown as CopyEvent);
    expect(result.current.jobs[0].pct).toBe(10); // untouched
  });

  it("startCopy enqueues and resyncs; cancel and replace call through", async () => {
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    const req = job().request;
    const id = await act(async () => result.current.startCopy(req));
    expect(id).toBe(7);
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy", { job: req });

    await act(async () => result.current.cancel(1));
    expect(mockInvoke).toHaveBeenCalledWith("browser_cancel_copy", { jobId: 1 });

    await act(async () => result.current.replaceJob(job()));
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy", {
      job: { ...req, replace: true },
    });
  });

  it("dismiss never hides a running row", async () => {
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    expect(result.current.jobs[0].state).toBe("running");
    act(() => result.current.dismiss(1));
    expect(result.current.jobs).toHaveLength(1); // still visible
  });

  it("dismiss hides terminal (done) rows", async () => {
    mockInvoke.mockImplementation((async (cmd: string) => {
      if (cmd === "browser_copy_jobs") return [job({ state: "done", pct: 100 })];
      return null;
    }) as unknown as typeof invoke);
    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));
    act(() => result.current.dismiss(1));
    expect(result.current.jobs).toHaveLength(0);
  });

  it("#19: snapshotError retry timer is not starved by 4 Hz progress events", async () => {
    vi.useFakeTimers();
    try {
      let snapCalls = 0;
      let failOnce = false;
      mockInvoke.mockImplementation((async (cmd: string) => {
        if (cmd === "browser_copy_jobs") {
          snapCalls += 1;
          if (failOnce) {
            failOnce = false;
            throw new Error("transient ipc failure");
          }
          return [job({ id: 1, state: "running", pct: 10, rev: 1 })];
        }
        return null;
      }) as unknown as typeof invoke);

      const { result } = renderHook(() => useBrowserTransfers());
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(result.current.jobs).toHaveLength(1);

      // Force a transient resync failure -> sets snapshotError with 500ms backoff.
      failOnce = true;
      await act(async () => {
        await result.current.resync();
      });
      expect(result.current.snapshotError).toMatch(/transient ipc failure/i);
      const callsAfterError = snapCalls;

      // Emit 4 Hz (every 200ms) progress events for 600ms -> MUST NOT reset the 500ms retry timer!
      for (let i = 1; i <= 3; i++) {
        await act(async () => {
          vi.advanceTimersByTime(200);
          eventCb!({ payload: { jobId: 1, event: "progress", rev: 1 + i, pct: 10 + i * 10, rate: "5 MB/s", file: "a.txt" } });
          await Promise.resolve();
          await Promise.resolve();
        });
      }

      // The 500ms retry fired at t=500ms and cleared snapshotError!
      expect(snapCalls).toBeGreaterThan(callsAfterError);
      expect(result.current.snapshotError).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("retry invokes browser_copy_retry with id & onlyFailed, and falls back to browser_copy when unsupported", async () => {
    const failedJob = job({
      id: 4,
      state: "failed",
      error: "connection reset",
      failedItems: [
        { name: "b.txt", error: "permission denied", kind: "denied" },
      ],
      request: {
        ...job().request,
        names: ["a.txt", "b.txt"],
      },
    });
    const retriedSnap = job({ id: 4, state: "queued", pct: 0, rev: 2 });

    // Case 1: backend supports browser_copy_retry
    mockInvoke.mockImplementation((async (cmd: string) => {
      if (cmd === "browser_copy_jobs") return [failedJob];
      if (cmd === "browser_copy_retry") return retriedSnap;
      return null;
    }) as unknown as typeof invoke);

    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(1));

    await act(async () => {
      await result.current.retry(4, false);
    });
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy_retry", {
      id: 4,
      onlyFailed: false,
    });

    await act(async () => {
      await result.current.retry(4, true);
    });
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy_retry", {
      id: 4,
      onlyFailed: true,
    });

    // Case 2: older backend/mock rejects with unknown command -> falls back to browser_copy
    mockInvoke.mockImplementation((async (cmd: string) => {
      if (cmd === "browser_copy_jobs") return [failedJob];
      if (cmd === "browser_copy_retry") throw new Error("Command browser_copy_retry not found");
      if (cmd === "browser_copy") return 99;
      return null;
    }) as unknown as typeof invoke);

    await act(async () => {
      const res = await result.current.retry(4, true);
      expect(res).toBe(99);
    });
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy", {
      job: { ...failedJob.request, names: ["b.txt"] },
    });

    // Case 3: real backend error (non-unsupported) surfaces in actionErrors and does NOT fall back
    mockInvoke.mockImplementation((async (cmd: string) => {
      if (cmd === "browser_copy_jobs") return [failedJob];
      if (cmd === "browser_copy_retry") throw { kind: "denied", message: "Permission denied" };
      if (cmd === "browser_copy") return 100;
      return null;
    }) as unknown as typeof invoke);

    const copyCallsBefore = mockInvoke.mock.calls.filter(([c]) => c === "browser_copy").length;
    await act(async () => {
      await result.current.retry(4, false);
    });
    expect(mockInvoke.mock.calls.filter(([c]) => c === "browser_copy")).toHaveLength(copyCallsBefore);
    expect(result.current.actionErrors[4]).toContain("Permission denied");
  });

  it("pause and resume invoke browser_copy_pause and browser_copy_resume and keep retrying/paused non-terminal", async () => {
    const retryingJob = job({
      id: 2,
      state: "retrying",
      attempt: 2,
      maxAttempts: 5,
      nextRetryAtMs: Date.now() + 5000,
      resumedBytes: 1024,
      rev: 3,
    });
    const pausedJob = job({ id: 3, state: "paused", pct: 45, rev: 1 });
    mockInvoke.mockImplementation((async (cmd: string) => {
      if (cmd === "browser_copy_jobs") return [retryingJob, pausedJob];
      return null;
    }) as unknown as typeof invoke);

    const { result } = renderHook(() => useBrowserTransfers());
    await waitFor(() => expect(result.current.jobs).toHaveLength(2));

    // Dismissing retrying or paused jobs must not hide them (active/non-terminal).
    act(() => {
      result.current.dismiss(2);
      result.current.dismiss(3);
    });
    expect(result.current.jobs).toHaveLength(2);

    await act(async () => {
      await result.current.pause(2);
      await result.current.resume(3);
    });
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy_pause", { id: 2 });
    expect(mockInvoke).toHaveBeenCalledWith("browser_copy_resume", { id: 3 });

    // Live retrying/paused/resumed/done events patch metadata in place.
    emit({
      jobId: 2,
      event: "paused",
      rev: 4,
    });
    expect(result.current.jobs.find((j) => j.id === 2)?.state).toBe("paused");

    emit({
      jobId: 2,
      event: "done",
      ok: true,
      pct: 100,
      verified: "end_to_end",
      resumedBytes: 2048,
      rev: 5,
    });
    const finished = result.current.jobs.find((j) => j.id === 2);
    expect(finished?.state).toBe("done");
    expect(finished?.verified).toBe("end_to_end");
    expect(finished?.resumedBytes).toBe(2048);
  });

  it("guards.ts sanitizes new CopyStatus states, reliability fields, failedItems, and CopyEvents", () => {
    expect(isActiveJobState("queued")).toBe(true);
    expect(isActiveJobState("running")).toBe(true);
    expect(isActiveJobState("retrying")).toBe(true);
    expect(isActiveJobState("paused")).toBe(true);
    expect(isActiveJobState("done")).toBe(false);
    expect(isActiveJobState("error")).toBe(false);
    expect(isActiveJobState("failed")).toBe(false);
    expect(isActiveJobState("cancelled")).toBe(false);
    expect(isFailedJobState("failed")).toBe(true);
    expect(isFailedJobState("error")).toBe(true);

    const richJob = job({
      state: "retrying",
      attempt: 2,
      maxAttempts: 5,
      nextRetryAtMs: 1700000005000,
      resumedBytes: 4096,
      bytesTransferred: 4096,
      totalBytes: 10240,
      verified: "end_to_end",
      kind: "timeout",
      failedItems: [
        { name: "ok.bin", error: "denied", kind: "denied" },
        // malformed entry should be filtered out, not crash or drop valid items
        { name: "", error: "bad" },
      ],
    });
    const cleaned = sanitizeJobs([
      richJob,
      { ...job(), state: "error", kind: "diskfull" },
      { ...job(), attempt: -1 },
      { ...job(), verified: "bogus" },
      { ...job(), failedItems: "not-an-array" },
    ]);
    expect(cleaned).toHaveLength(2);
    expect(cleaned[0].state).toBe("retrying");
    expect(cleaned[0].attempt).toBe(2);
    expect(cleaned[0].maxAttempts).toBe(5);
    expect(cleaned[0].nextRetryAtMs).toBe(1700000005000);
    expect(cleaned[0].resumedBytes).toBe(4096);
    expect(cleaned[0].verified).toBe("end_to_end");
    expect(cleaned[0].failedItems).toEqual([{ name: "ok.bin", error: "denied", kind: "denied" }]);
    expect(cleaned[1].state).toBe("error");
    expect(cleaned[1].kind).toBe("diskfull");

    expect(
      sanitizeCopyEvent({
        jobId: 1,
        event: "retrying",
        attempt: 2,
        maxAttempts: 5,
        nextRetryAtMs: 1700000005000,
        resumedBytes: 512,
      }),
    ).not.toBeNull();
    expect(sanitizeCopyEvent({ jobId: 1, event: "paused" })).not.toBeNull();
    expect(sanitizeCopyEvent({ jobId: 1, event: "resumed", state: "running" })).not.toBeNull();
    expect(sanitizeCopyEvent({ jobId: 1, event: "done", ok: true, verified: "invalid" })).toBeNull();
  });
});
