import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { RunDetailResponse, TurnRun, TurnStreamEvent } from "../api/types";
import { TurnInspector } from "../components/TurnInspector";

class MockEventSource {
  static instances: MockEventSource[] = [];
  readonly url: string;
  closed = false;
  onerror: ((ev: Event) => void) | null = null;
  private listeners = new Map<string, Set<(ev: Event) => void>>();

  constructor(url: string) {
    this.url = url;
    MockEventSource.instances.push(this);
  }

  addEventListener(type: string, listener: (ev: Event) => void) {
    const set = this.listeners.get(type) ?? new Set();
    set.add(listener);
    this.listeners.set(type, set);
  }

  removeEventListener(type: string, listener: (ev: Event) => void) {
    this.listeners.get(type)?.delete(listener);
  }

  close() {
    this.closed = true;
  }

  emit(type: string, data?: unknown, lastEventId = "") {
    if (this.closed) {
      return;
    }
    const ev = new MessageEvent(type, {
      data: typeof data === "string" ? data : JSON.stringify(data),
      lastEventId,
    });
    for (const fn of this.listeners.get(type) ?? []) {
      fn(ev);
    }
  }

  emitError() {
    if (this.closed) {
      return;
    }
    this.onerror?.(new Event("error"));
  }
}

function makeTurnRun(overrides: Partial<TurnRun> = {}): TurnRun {
  return {
    id: "trn_1",
    actor: "coder:alpha",
    build_id: "bld_1",
    runner: "agy",
    model: "gemini-2.5-pro",
    started_at: "2026-01-01T00:00:00Z",
    ended_at: null,
    exit_code: null,
    duration_ms: null,
    transcript_path: "runs/trn_1.log",
    input_tokens: null,
    output_tokens: null,
    cached_tokens: null,
    total_tokens: null,
    ...overrides,
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

async function flushMicrotasks(rounds = 6) {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
  }
}

describe("TurnInspector (single-authority SSE, REST ordering, reconnect dedup & throttled Raw Log)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    MockEventSource.instances = [];
    vi.stubGlobal("EventSource", MockEventSource);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("streams an active turn, updates metadata on turn_done, and closes EventSource immediately", async () => {
    const activeRun = makeTurnRun();
    const completedRun = makeTurnRun({
      ended_at: "2026-01-01T00:00:12Z",
      exit_code: 0,
      duration_ms: 12000,
      total_tokens: 900,
    });

    vi.stubGlobal(
      "fetch",
      vi.fn(async () =>
        jsonResponse({
          turn_run: activeRun,
          transcript_available: true,
          // REST returns events too — must be ignored to prevent duplication!
          events: [{ kind: "text", text: "Hello ", delta: true }],
          next_offset: 10,
          raw_log: null,
        } satisfies RunDetailResponse),
      ),
    );

    render(<TurnInspector turnId="trn_1" onClose={() => {}} />);
    await act(async () => {
      await flushMicrotasks();
    });

    const es = MockEventSource.instances[0];
    expect(es.url).toBe("/api/runs/trn_1/stream");

    await act(async () => {
      es.emit("turn_event", { kind: "text", text: "Hello ", delta: true }, "1");
      es.emit("turn_event", { kind: "text", text: "world", delta: true }, "2");
    });

    const textBlocks = screen.getAllByTestId("turn-assistant-text");
    expect(textBlocks).toHaveLength(1);
    expect(textBlocks[0].textContent).toBe("Hello world");

    await act(async () => {
      es.emit("turn_done", { turn_run: completedRun, events_emitted: 2 });
    });

    expect(es.closed).toBe(true);
    expect(screen.getByTestId("turn-stream-state").textContent).toBe("exit 0");
    expect(screen.getByTestId("turn-usage-tokens").textContent).toContain("900");
  });

  it("handles an already-completed turn with zero duplicates and protects turn_done metadata from slow REST responses", async () => {
    const staleActiveRun = makeTurnRun({ ended_at: null, exit_code: null });
    const finalCompletedRun = makeTurnRun({
      ended_at: "2026-01-01T00:00:05Z",
      exit_code: 0,
      duration_ms: 5000,
      total_tokens: 420,
    });
    const sampleEvent: TurnStreamEvent = {
      kind: "text",
      text: "Completed response",
      delta: false,
    };

    // Delay REST so SSE completes BEFORE REST resolves!
    let resolveRest: ((r: Response) => void) | null = null;
    vi.stubGlobal(
      "fetch",
      vi.fn(
        () =>
          new Promise<Response>((resolve) => {
            resolveRest = resolve;
          }),
      ),
    );

    render(<TurnInspector turnId="trn_1" onClose={() => {}} />);
    const es = MockEventSource.instances[0];

    await act(async () => {
      es.emit("turn_event", sampleEvent, "1");
      es.emit("turn_done", { turn_run: finalCompletedRun, events_emitted: 1 });
    });

    expect(es.closed).toBe(true);
    expect(screen.getByTestId("turn-stream-state").textContent).toBe("exit 0");

    // Now resolve the slow REST response carrying older active metadata + duplicate events!
    await act(async () => {
      resolveRest!(
        jsonResponse({
          turn_run: staleActiveRun,
          transcript_available: true,
          events: [sampleEvent],
          next_offset: 50,
          raw_log: null,
        } satisfies RunDetailResponse),
      );
      await flushMicrotasks();
    });

    // Zero duplicate entries and final metadata MUST NOT regress!
    const textBlocks = screen.getAllByTestId("turn-assistant-text");
    expect(textBlocks).toHaveLength(1);
    expect(textBlocks[0].textContent).toBe("Completed response");
    expect(screen.getByTestId("turn-stream-state").textContent).toBe("exit 0");
    expect(screen.getByTestId("turn-usage-tokens").textContent).toContain("420");
  });

  it("deduplicates SSE reconnect replays via lastSeqRef and resets cleanly on turnId switch", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const id = String(input).includes("trn_2") ? "trn_2" : "trn_1";
        return jsonResponse({
          turn_run: makeTurnRun({ id }),
          transcript_available: true,
          events: [],
          next_offset: 0,
          raw_log: null,
        } satisfies RunDetailResponse);
      }),
    );

    const { rerender } = render(
      <TurnInspector turnId="trn_1" onClose={() => {}} />,
    );
    const es1 = MockEventSource.instances[0];

    await act(async () => {
      es1.emit("turn_event", { kind: "text", text: "Part1 ", delta: true }, "1");
      es1.emit("turn_event", { kind: "text", text: "Part2 ", delta: true }, "2");
      // Simulate transport reconnect error then replay of ids 1..2 plus new id 3!
      es1.emitError();
      es1.emit("turn_event", { kind: "text", text: "Part1 ", delta: true }, "1");
      es1.emit("turn_event", { kind: "text", text: "Part2 ", delta: true }, "2");
      es1.emit("turn_event", { kind: "text", text: "Part3", delta: true }, "3");
    });

    expect(screen.getByTestId("turn-assistant-text").textContent).toBe(
      "Part1 Part2 Part3",
    );

    // Switching turnId closes es1, clears entries, and resets lastSeqRef so id "1" is accepted!
    rerender(<TurnInspector turnId="trn_2" onClose={() => {}} />);
    expect(es1.closed).toBe(true);
    const es2 = MockEventSource.instances[1];
    expect(es2.url).toBe("/api/runs/trn_2/stream");

    await act(async () => {
      es2.emit("turn_event", { kind: "text", text: "Turn 2 fresh", delta: false }, "1");
    });
    expect(screen.getByTestId("turn-assistant-text").textContent).toBe(
      "Turn 2 fresh",
    );
  });

  it("polls raw=true every ~1.5s while active and Raw Log is ON, refreshes once on turn_done, never mutates parsed entries, and stops on toggle-off/unmount", async () => {
    const activeRun = makeTurnRun();
    const completedRun = makeTurnRun({
      ended_at: "2026-01-01T00:00:10Z",
      exit_code: 0,
      duration_ms: 10000,
    });

    let rawCallCount = 0;
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("raw=true")) {
        rawCallCount += 1;
        return jsonResponse({
          turn_run: activeRun,
          transcript_available: true,
          events: [{ kind: "text", text: "MUST_BE_IGNORED", delta: false }],
          next_offset: rawCallCount * 20,
          raw_log: `raw snapshot #${rawCallCount}`,
        } satisfies RunDetailResponse);
      }
      return jsonResponse({
        turn_run: activeRun,
        transcript_available: true,
        events: [],
        next_offset: 0,
        raw_log: null,
      } satisfies RunDetailResponse);
    });
    vi.stubGlobal("fetch", fetchMock);

    const { unmount } = render(
      <TurnInspector turnId="trn_1" onClose={() => {}} />,
    );
    const es = MockEventSource.instances[0];

    await act(async () => {
      await flushMicrotasks();
      es.emit("turn_event", { kind: "text", text: "SSE only text", delta: false }, "1");
    });

    // Toggle Raw Log ON -> immediate fetch #1.
    fireEvent.click(screen.getByTestId("turn-raw-toggle"));
    await act(async () => {
      await flushMicrotasks();
    });
    expect(rawCallCount).toBe(1);
    expect(screen.getByTestId("turn-raw-log").textContent).toBe("raw snapshot #1");

    // Advance 1500ms -> throttled refresh #2.
    await act(async () => {
      vi.advanceTimersByTime(1500);
      await flushMicrotasks();
    });
    expect(rawCallCount).toBe(2);
    expect(screen.getByTestId("turn-raw-log").textContent).toBe("raw snapshot #2");

    // Emit turn_done while Raw Log is ON -> triggers one final raw fetch (#3), then stops polling!
    await act(async () => {
      es.emit("turn_done", { turn_run: completedRun, events_emitted: 1 });
      await flushMicrotasks();
    });
    expect(rawCallCount).toBe(3);
    expect(screen.getByTestId("turn-raw-log").textContent).toBe("raw snapshot #3");

    // Advance another 5s -> NO further raw polling after completion!
    await act(async () => {
      vi.advanceTimersByTime(5000);
      await flushMicrotasks();
    });
    expect(rawCallCount).toBe(3);

    // Toggle Raw Log OFF -> parsed view must still contain ONLY the SSE text (not MUST_BE_IGNORED).
    fireEvent.click(screen.getByTestId("turn-raw-toggle"));
    expect(screen.getByTestId("turn-assistant-text").textContent).toBe(
      "SSE only text",
    );

    unmount();
  });

  it("renders a clean empty state when transcript_available is false", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () =>
        jsonResponse({
          turn_run: makeTurnRun({
            ended_at: "2026-01-01T00:00:02Z",
            exit_code: 0,
            duration_ms: 2000,
          }),
          transcript_available: false,
          events: [],
          next_offset: 0,
          raw_log: null,
        } satisfies RunDetailResponse),
      ),
    );

    render(<TurnInspector turnId="trn_missing" onClose={() => {}} />);
    await act(async () => {
      await flushMicrotasks();
    });

    expect(screen.getByTestId("turn-transcript-unavailable")).toBeTruthy();
  });
});
