// @vitest-environment jsdom
import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, cleanup } from "@testing-library/react";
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
