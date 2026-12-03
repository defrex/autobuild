import type { TurnStreamEvent, TurnUsage } from "../api/types";

export interface CoalescedToolResult {
  name?: string | null;
  call_id?: string | null;
  output?: string | null;
  exit_code?: number | null;
  is_error: boolean;
  duration_ms?: number | null;
}

export type CoalescedTurnEntry =
  | {
      id: string;
      kind: "init";
      runner: string;
      session_id?: string | null;
      model?: string | null;
    }
  | {
      id: string;
      kind: "thinking";
      text: string;
    }
  | {
      id: string;
      kind: "assistant_text";
      text: string;
      fromDelta: boolean;
    }
  | {
      id: string;
      kind: "tool_call";
      name: string;
      call_id?: string | null;
      input?: unknown;
      summary?: string | null;
      result?: CoalescedToolResult;
    }
  | {
      id: string;
      kind: "tool_result";
      name?: string | null;
      call_id?: string | null;
      output?: string | null;
      exit_code?: number | null;
      is_error: boolean;
      duration_ms?: number | null;
    }
  | {
      id: string;
      kind: "result";
      status?: string | null;
      text?: string | null;
      duration_ms?: number | null;
      is_error: boolean;
    }
  | {
      id: string;
      kind: "stderr";
      text: string;
    }
  | {
      id: string;
      kind: "raw";
      text: string;
    };

export interface CoalescedTurnSummary {
  entries: CoalescedTurnEntry[];
  usage: TurnUsage | null;
  model: string | null;
  runner: string | null;
}

function addOptNumber(
  dst: number | null,
  src: number | null | undefined,
): number | null {
  if (src === null || src === undefined) {
    return dst;
  }
  return (dst ?? 0) + src;
}

function isUsageEmpty(u: TurnUsage): boolean {
  return (
    u.input_tokens === null &&
    u.output_tokens === null &&
    u.cached_tokens === null &&
    u.total_tokens === null
  );
}

function backfillTotalTokens(usage: TurnUsage): TurnUsage {
  if (
    usage.total_tokens === null &&
    (usage.input_tokens !== null || usage.output_tokens !== null)
  ) {
    return {
      ...usage,
      total_tokens: (usage.input_tokens ?? 0) + (usage.output_tokens ?? 0),
    };
  }
  return usage;
}

/**
 * Transforms raw `TurnStreamEvent[]` into display-ready coalesced entries and
 * authoritative token usage, mirroring `src/stream.rs` semantics verbatim:
 * - `text.delta === true` appends to the preceding `assistant_text` entry.
 * - `text.delta === false` replaces a preceding non-delta snapshot when
 *   identical or progressive (`codex` `item.updated` -> `item.completed`),
 *   deduplicates exact matches against a preceding delta block, and otherwise
 *   starts a new `assistant_text` entry (`claude` separate text blocks).
 * - `tool_result` attaches to a matching `tool_call` by non-empty `call_id`,
 *   or renders as a standalone `tool_result` entry when `call_id` is absent or
 *   unmatched.
 * - `usage` mirrors `UsageAccumulator`: `final_total === true` overrides
 *   accumulated increments rather than summing on top, with `total_tokens`
 *   backfill.
 */
export function coalesceTurnEvents(
  events: readonly TurnStreamEvent[],
): CoalescedTurnSummary {
  const entries: CoalescedTurnEntry[] = [];
  const toolCallIndexById = new Map<string, number>();

  let finalUsage: TurnUsage | null = null;
  const incrementalUsage: TurnUsage = {
    input_tokens: null,
    output_tokens: null,
    cached_tokens: null,
    total_tokens: null,
  };
  let model: string | null = null;
  let runner: string | null = null;

  for (let i = 0; i < events.length; i += 1) {
    const ev = events[i];
    switch (ev.kind) {
      case "init": {
        runner = ev.runner || runner;
        if (ev.model) {
          model = ev.model;
        }
        entries.push({
          id: `e-${i}`,
          kind: "init",
          runner: ev.runner,
          session_id: ev.session_id ?? null,
          model: ev.model ?? null,
        });
        break;
      }

      case "thinking": {
        const last = entries[entries.length - 1];
        if (last && last.kind === "thinking") {
          if (ev.text === last.text) {
            // Exact repeated snapshot: ignore.
          } else if (ev.text.startsWith(last.text)) {
            // Progressive reasoning snapshot (e.g. codex updated -> completed).
            last.text = ev.text;
          } else {
            last.text += ev.text;
          }
        } else {
          entries.push({
            id: `e-${i}`,
            kind: "thinking",
            text: ev.text,
          });
        }
        break;
      }

      case "text": {
        const last = entries[entries.length - 1];
        if (ev.delta) {
          if (last && last.kind === "assistant_text") {
            last.text += ev.text;
          } else {
            entries.push({
              id: `e-${i}`,
              kind: "assistant_text",
              text: ev.text,
              fromDelta: true,
            });
          }
        } else if (
          last &&
          last.kind === "assistant_text" &&
          !last.fromDelta &&
          (ev.text === last.text || ev.text.startsWith(last.text))
        ) {
          // Progressive snapshot replacement (`codex` item.updated -> item.completed).
          last.text = ev.text;
        } else if (
          last &&
          last.kind === "assistant_text" &&
          last.fromDelta &&
          ev.text === last.text
        ) {
          // Exact final text mirroring streamed delta block: deduplicate.
        } else {
          entries.push({
            id: `e-${i}`,
            kind: "assistant_text",
            text: ev.text,
            fromDelta: false,
          });
        }
        break;
      }

      case "tool_call": {
        const idx = entries.length;
        entries.push({
          id: `e-${i}`,
          kind: "tool_call",
          name: ev.name,
          call_id: ev.call_id ?? null,
          input: ev.input,
          summary: ev.summary ?? null,
        });
        if (ev.call_id && ev.call_id.length > 0) {
          toolCallIndexById.set(ev.call_id, idx);
        }
        break;
      }

      case "tool_result": {
        const callId = ev.call_id ?? null;
        const matchedIdx =
          callId && callId.length > 0 ? toolCallIndexById.get(callId) : undefined;
        if (matchedIdx !== undefined) {
          const target = entries[matchedIdx];
          if (target && target.kind === "tool_call") {
            target.result = {
              name: ev.name ?? target.name,
              call_id: callId,
              output: ev.output ?? null,
              exit_code: ev.exit_code ?? null,
              is_error: ev.is_error,
              duration_ms: ev.duration_ms ?? null,
            };
            break;
          }
        }
        // Standalone fallback when `call_id` is absent or unmatched.
        entries.push({
          id: `e-${i}`,
          kind: "tool_result",
          name: ev.name ?? null,
          call_id: callId,
          output: ev.output ?? null,
          exit_code: ev.exit_code ?? null,
          is_error: ev.is_error,
          duration_ms: ev.duration_ms ?? null,
        });
        break;
      }

      case "usage": {
        const normalized: TurnUsage = {
          input_tokens: ev.usage.input_tokens ?? null,
          output_tokens: ev.usage.output_tokens ?? null,
          cached_tokens: ev.usage.cached_tokens ?? null,
          total_tokens: ev.usage.total_tokens ?? null,
        };
        if (ev.final_total) {
          finalUsage = normalized;
        } else {
          incrementalUsage.input_tokens = addOptNumber(
            incrementalUsage.input_tokens,
            normalized.input_tokens,
          );
          incrementalUsage.output_tokens = addOptNumber(
            incrementalUsage.output_tokens,
            normalized.output_tokens,
          );
          incrementalUsage.cached_tokens = addOptNumber(
            incrementalUsage.cached_tokens,
            normalized.cached_tokens,
          );
          incrementalUsage.total_tokens = addOptNumber(
            incrementalUsage.total_tokens,
            normalized.total_tokens,
          );
        }
        break;
      }

      case "result": {
        entries.push({
          id: `e-${i}`,
          kind: "result",
          status: ev.status ?? null,
          text: ev.text ?? null,
          duration_ms: ev.duration_ms ?? null,
          is_error: ev.is_error,
        });
        break;
      }

      case "stderr": {
        const last = entries[entries.length - 1];
        if (last && last.kind === "stderr") {
          last.text += `\n${ev.text}`;
        } else {
          entries.push({
            id: `e-${i}`,
            kind: "stderr",
            text: ev.text,
          });
        }
        break;
      }

      case "raw": {
        entries.push({
          id: `e-${i}`,
          kind: "raw",
          text: ev.text,
        });
        break;
      }
    }
  }

  const chosen = finalUsage ?? (isUsageEmpty(incrementalUsage) ? null : incrementalUsage);
  const usage = chosen ? backfillTotalTokens({ ...chosen }) : null;

  return {
    entries,
    usage,
    model,
    runner,
  };
}
