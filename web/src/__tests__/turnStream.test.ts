import { describe, expect, it } from "vitest";
import type { TurnStreamEvent } from "../api/types";
import { coalesceTurnEvents } from "../utils/turnStream";

describe("coalesceTurnEvents", () => {
  it("concatenates agy delta=true text events into one assistant block", () => {
    const events: TurnStreamEvent[] = [
      { kind: "init", runner: "agy", model: "gemini-2.5-pro" },
      { kind: "text", text: "Hello ", delta: true },
      { kind: "text", text: "world!", delta: true },
    ];

    const res = coalesceTurnEvents(events);
    expect(res.runner).toBe("agy");
    expect(res.model).toBe("gemini-2.5-pro");
    const texts = res.entries.filter((e) => e.kind === "assistant_text");
    expect(texts).toHaveLength(1);
    expect(texts[0].text).toBe("Hello world!");
  });

  it("replaces progressive codex non-delta snapshots without double-counting and preserves distinct claude blocks", () => {
    const events: TurnStreamEvent[] = [
      // Codex progressive item.updated -> item.completed
      { kind: "text", text: "Checking files", delta: false },
      { kind: "text", text: "Checking files and running tests", delta: false },
      // Exact duplicate snapshot
      { kind: "text", text: "Checking files and running tests", delta: false },
      // Distinct Claude text block (not prefixed by previous text)
      { kind: "text", text: "Second independent paragraph.", delta: false },
    ];

    const res = coalesceTurnEvents(events);
    const texts = res.entries.filter((e) => e.kind === "assistant_text");
    expect(texts).toHaveLength(2);
    expect(texts[0].text).toBe("Checking files and running tests");
    expect(texts[1].text).toBe("Second independent paragraph.");
  });

  it("mirrors UsageAccumulator: sums final_total=false increments and lets final_total=true override without double-counting", () => {
    const incrementalOnly: TurnStreamEvent[] = [
      {
        kind: "usage",
        final_total: false,
        usage: {
          input_tokens: 100,
          output_tokens: 40,
          cached_tokens: 10,
          total_tokens: null,
        },
      },
      {
        kind: "usage",
        final_total: false,
        usage: {
          input_tokens: 200,
          output_tokens: 60,
          cached_tokens: null,
          total_tokens: null,
        },
      },
    ];
    const incRes = coalesceTurnEvents(incrementalOnly);
    expect(incRes.usage).toEqual({
      input_tokens: 300,
      output_tokens: 100,
      cached_tokens: 10,
      total_tokens: 400, // backfilled from input + output
    });

    const withFinalTotal: TurnStreamEvent[] = [
      ...incrementalOnly,
      {
        kind: "usage",
        final_total: true,
        usage: {
          input_tokens: 310,
          output_tokens: 105,
          cached_tokens: 15,
          total_tokens: 415,
        },
      },
    ];
    const finalRes = coalesceTurnEvents(withFinalTotal);
    expect(finalRes.usage).toEqual({
      input_tokens: 310,
      output_tokens: 105,
      cached_tokens: 15,
      total_tokens: 415,
    });
  });

  it("pairs tool_call and tool_result by call_id and emits standalone tool_result when call_id is missing or unmatched", () => {
    const events: TurnStreamEvent[] = [
      {
        kind: "tool_call",
        name: "run_command",
        call_id: "call_1",
        input: { cmd: "cargo test" },
      },
      {
        kind: "tool_result",
        name: "run_command",
        call_id: "call_1",
        output: "ok",
        exit_code: 0,
        is_error: false,
        duration_ms: 420,
      },
      {
        kind: "tool_result",
        name: "orphan_no_id",
        call_id: null,
        output: "standalone output",
        is_error: false,
      },
      {
        kind: "tool_result",
        name: "orphan_unmatched_id",
        call_id: "unknown_99",
        output: "failed",
        is_error: true,
      },
    ];

    const res = coalesceTurnEvents(events);
    expect(res.entries).toHaveLength(3);

    const paired = res.entries[0];
    expect(paired.kind).toBe("tool_call");
    if (paired.kind === "tool_call") {
      expect(paired.result?.output).toBe("ok");
      expect(paired.result?.exit_code).toBe(0);
    }

    expect(res.entries[1]).toMatchObject({
      kind: "tool_result",
      name: "orphan_no_id",
      output: "standalone output",
    });
    expect(res.entries[2]).toMatchObject({
      kind: "tool_result",
      name: "orphan_unmatched_id",
      is_error: true,
    });
  });
});
