import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  ArrowDown,
  Brain,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Clock,
  Cpu,
  FileCode2,
  Radio,
  Terminal,
  Wrench,
  X,
  XCircle,
} from "lucide-react";
import { fetchRunDetail, isAbortError } from "../api/client";
import type {
  StreamErrorEvent,
  TurnDoneEvent,
  TurnRun,
  TurnStreamEvent,
} from "../api/types";
import { useNowTick } from "../hooks/useNowTick";
import { formatDuration, formatElapsedSince, formatTokens } from "../utils/format";
import {
  coalesceTurnEvents,
  type CoalescedTurnEntry,
} from "../utils/turnStream";
import { MarkdownBody } from "./MarkdownBody";

const RAW_REFRESH_INTERVAL_MS = 1500;

export interface TurnInspectorProps {
  turnId: string;
  onClose: () => void;
}

type StreamState = "connecting" | "streaming" | "reconnecting" | "done" | "error";

function formatJsonPreview(value: unknown): string {
  if (typeof value === "string") {
    return value;
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function ThinkingBlock({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  const firstLine = text.split("\n")[0]?.slice(0, 90) ?? "";

  return (
    <div className="turn-entry turn-entry--thinking">
      <button
        type="button"
        className="turn-entry__toggle"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
      >
        {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        <Brain size={13} />
        <span className="turn-entry__label">Thinking</span>
        {!open && firstLine && (
          <span className="turn-entry__preview">{firstLine}</span>
        )}
      </button>
      {open && <pre className="turn-entry__pre">{text}</pre>}
    </div>
  );
}

function ToolCallBlock({
  entry,
}: {
  entry: Extract<CoalescedTurnEntry, { kind: "tool_call" }>;
}) {
  const [open, setOpen] = useState(Boolean(entry.result?.is_error));
  const hasError = entry.result?.is_error === true;
  const isDone = entry.result !== undefined;

  return (
    <div
      className={`turn-entry turn-entry--tool${
        hasError ? " turn-entry--error" : ""
      }`}
    >
      <button
        type="button"
        className="turn-entry__toggle"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
      >
        {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        <Wrench size={13} />
        <span className="mono turn-entry__tool-name">{entry.name}</span>
        {entry.summary && (
          <span className="turn-entry__preview mono">{entry.summary}</span>
        )}
        <span className="turn-entry__tool-status">
          {!isDone ? (
            <span className="pill pill--sky">running</span>
          ) : hasError ? (
            <span className="pill pill--rose">
              error
              {entry.result?.exit_code !== null &&
              entry.result?.exit_code !== undefined
                ? ` (${entry.result.exit_code})`
                : ""}
            </span>
          ) : (
            <span className="pill pill--emerald">
              ok
              {entry.result?.duration_ms != null
                ? ` · ${formatDuration(entry.result.duration_ms)}`
                : ""}
            </span>
          )}
        </span>
      </button>

      {open && (
        <div className="turn-entry__details">
          {entry.input !== undefined && entry.input !== null && (
            <div className="turn-entry__section">
              <div className="turn-entry__sublabel">Input</div>
              <pre className="turn-entry__pre">
                {formatJsonPreview(entry.input)}
              </pre>
            </div>
          )}
          {entry.result && (
            <div className="turn-entry__section">
              <div className="turn-entry__sublabel">
                Output
                {entry.result.exit_code !== null &&
                entry.result.exit_code !== undefined
                  ? ` (exit ${entry.result.exit_code})`
                  : ""}
              </div>
              <pre className="turn-entry__pre">
                {entry.result.output ?? "(no output)"}
              </pre>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

function StandaloneToolResultBlock({
  entry,
}: {
  entry: Extract<CoalescedTurnEntry, { kind: "tool_result" }>;
}) {
  const [open, setOpen] = useState(entry.is_error);
  return (
    <div
      className={`turn-entry turn-entry--tool${
        entry.is_error ? " turn-entry--error" : ""
      }`}
    >
      <button
        type="button"
        className="turn-entry__toggle"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
      >
        {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        <Wrench size={13} />
        <span className="mono turn-entry__tool-name">
          {entry.name || "tool_result"}
        </span>
        <span className="turn-entry__tool-status">
          <span
            className={`pill ${entry.is_error ? "pill--rose" : "pill--emerald"}`}
          >
            {entry.is_error ? "error" : "ok"}
          </span>
        </span>
      </button>
      {open && (
        <div className="turn-entry__details">
          <pre className="turn-entry__pre">
            {entry.output ?? "(no output)"}
          </pre>
        </div>
      )}
    </div>
  );
}

/**
 * Live & Historical Turn Stream Inspector.
 *
 * Single Authoritative Source Contract (plan #286):
 * - Parsed `TurnStreamEvent[]` entries come EXCLUSIVELY from SSE
 *   (`/api/runs/:turn_id/stream`) with monotonic `lastSeqRef` dedup across
 *   reconnects and full reset on `turnId` change.
 * - REST (`GET /api/runs/:turn_id` and `?raw=true`) is used ONLY for `turn_run`
 *   metadata (never regressing `turn_done`), `transcript_available`, and
 *   `raw_log` text. `response.events` is explicitly ignored.
 * - Throttled (~1.5s, non-overlapping) `?raw=true` polling runs while Raw Log
 *   is open on an active turn, stops immediately on toggle-off / completion /
 *   error / turnId change / unmount, and performs one final raw fetch on
 *   `turn_done` if Raw Log is open.
 */
export function TurnInspector({ turnId, onClose }: TurnInspectorProps) {
  const [turnRun, setTurnRun] = useState<TurnRun | null>(null);
  const [transcriptAvailable, setTranscriptAvailable] = useState<
    boolean | null
  >(null);
  const [rawEvents, setRawEvents] = useState<TurnStreamEvent[]>([]);
  const [streamState, setStreamState] = useState<StreamState>("connecting");
  const [streamError, setStreamError] = useState<string | null>(null);
  const [metadataError, setMetadataError] = useState<string | null>(null);

  const [showRaw, setShowRaw] = useState(false);
  const [rawLog, setRawLog] = useState<string | null>(null);
  const [rawLoading, setRawLoading] = useState(false);

  const [followScroll, setFollowScroll] = useState(true);
  const bodyRef = useRef<HTMLDivElement | null>(null);

  // Refs for strict SSE/REST lifecycle isolation.
  const turnEpochRef = useRef(0);
  const lastSeqRef = useRef(0);
  const doneFromSseRef = useRef(false);
  const streamStateRef = useRef<StreamState>("connecting");
  streamStateRef.current = streamState;

  const showRawRef = useRef(showRaw);
  showRawRef.current = showRaw;

  const turnRunRef = useRef<TurnRun | null>(turnRun);
  turnRunRef.current = turnRun;

  const metaAbortRef = useRef<AbortController | null>(null);
  const rawAbortRef = useRef<AbortController | null>(null);
  const rawTimerRef = useRef<number | null>(null);
  const rawInFlightRef = useRef(false);

  const cancelRawPolling = useCallback(() => {
    if (rawTimerRef.current !== null) {
      window.clearTimeout(rawTimerRef.current);
      rawTimerRef.current = null;
    }
    rawAbortRef.current?.abort();
    rawAbortRef.current = null;
    rawInFlightRef.current = false;
  }, []);

  const applyRestMetadata = useCallback((incoming: TurnRun) => {
    setTurnRun((prev) => {
      // Never let a slow REST response regress authoritative `turn_done` metadata.
      if (doneFromSseRef.current) {
        return prev ?? incoming;
      }
      if (prev && prev.ended_at !== null && incoming.ended_at === null) {
        return prev;
      }
      return incoming;
    });
  }, []);

  const fetchRawOnce = useCallback(
    (expectedEpoch: number, scheduleNextIfActive: boolean) => {
      if (expectedEpoch !== turnEpochRef.current) {
        return;
      }
      if (rawInFlightRef.current) {
        return;
      }
      rawInFlightRef.current = true;
      setRawLoading(true);
      const controller = new AbortController();
      rawAbortRef.current = controller;

      fetchRunDetail(turnId, true, controller.signal)
        .then((res) => {
          if (expectedEpoch !== turnEpochRef.current || controller.signal.aborted) {
            return;
          }
          // Explicitly ignore `res.events` — SSE is the sole parsed-entry authority!
          applyRestMetadata(res.turn_run);
          setTranscriptAvailable(res.transcript_available);
          setRawLog(res.raw_log);
        })
        .catch((err) => {
          if (expectedEpoch !== turnEpochRef.current || isAbortError(err)) {
            return;
          }
          setMetadataError(
            err instanceof Error ? err.message : "Failed to load raw log",
          );
        })
        .finally(() => {
          if (rawAbortRef.current === controller) {
            rawAbortRef.current = null;
          }
          if (expectedEpoch !== turnEpochRef.current) {
            return;
          }
          rawInFlightRef.current = false;
          setRawLoading(false);

          const stillActive =
            streamStateRef.current !== "done" &&
            streamStateRef.current !== "error" &&
            !doneFromSseRef.current &&
            turnRunRef.current?.ended_at == null;

          if (scheduleNextIfActive && showRawRef.current && stillActive) {
            rawTimerRef.current = window.setTimeout(() => {
              rawTimerRef.current = null;
              fetchRawOnce(expectedEpoch, true);
            }, RAW_REFRESH_INTERVAL_MS);
          }
        });
    },
    [turnId, applyRestMetadata],
  );

  // 1. Primary lifecycle on `turnId` change: reset state, hydrate REST metadata, open SSE stream.
  useEffect(() => {
    const epoch = ++turnEpochRef.current;
    lastSeqRef.current = 0;
    doneFromSseRef.current = false;
    cancelRawPolling();
    metaAbortRef.current?.abort();

    setTurnRun(null);
    setTranscriptAvailable(null);
    setRawEvents([]);
    setStreamState("connecting");
    setStreamError(null);
    setMetadataError(null);
    setRawLog(null);
    setFollowScroll(true);

    // Fetch metadata via REST (`raw=false`). Explicitly ignore `res.events`.
    const metaController = new AbortController();
    metaAbortRef.current = metaController;
    fetchRunDetail(turnId, false, metaController.signal)
      .then((res) => {
        if (epoch !== turnEpochRef.current || metaController.signal.aborted) {
          return;
        }
        applyRestMetadata(res.turn_run);
        setTranscriptAvailable(res.transcript_available);
      })
      .catch((err) => {
        if (epoch !== turnEpochRef.current || isAbortError(err)) {
          return;
        }
        setMetadataError(
          err instanceof Error ? err.message : "Failed to load turn details",
        );
      });

    // Open single-authority SSE stream for parsed turn events.
    let es: EventSource | null = null;
    if (typeof EventSource !== "undefined") {
      es = new EventSource(`/api/runs/${encodeURIComponent(turnId)}/stream`);

      es.addEventListener("open", () => {
        if (epoch !== turnEpochRef.current || doneFromSseRef.current) {
          return;
        }
        setStreamState("streaming");
      });

      es.addEventListener("turn_event", (ev) => {
        if (epoch !== turnEpochRef.current) {
          return;
        }
        const msgEvent = ev as MessageEvent<string>;
        const seq = Number(msgEvent.lastEventId);
        if (Number.isFinite(seq) && seq > 0) {
          if (seq <= lastSeqRef.current) {
            // Reconnect replay deduplication.
            return;
          }
          lastSeqRef.current = seq;
        }
        try {
          const parsed = JSON.parse(msgEvent.data) as TurnStreamEvent;
          setStreamState("streaming");
          setTranscriptAvailable(true);
          setRawEvents((prev) => [...prev, parsed]);
        } catch {
          // Ignore malformed event payload.
        }
      });

      es.addEventListener("turn_done", (ev) => {
        if (epoch !== turnEpochRef.current) {
          return;
        }
        doneFromSseRef.current = true;
        try {
          const payload = JSON.parse(
            (ev as MessageEvent<string>).data,
          ) as TurnDoneEvent;
          if (payload.turn_run) {
            setTurnRun(payload.turn_run);
          }
        } catch {
          // Ignore malformed done payload.
        }
        setStreamState("done");
        // Immediately close EventSource to prevent native auto-reconnect replay loops!
        es?.close();
        cancelRawPolling();

        // If Raw Log is currently open, capture the final raw transcript footer once.
        if (showRawRef.current) {
          fetchRawOnce(epoch, false);
        }
      });

      es.addEventListener("stream_error", (ev) => {
        if (epoch !== turnEpochRef.current) {
          return;
        }
        let message = "Turn stream error";
        try {
          const payload = JSON.parse(
            (ev as MessageEvent<string>).data,
          ) as StreamErrorEvent;
          if (payload.error) {
            message = payload.error;
          }
        } catch {
          // Keep default error message.
        }
        setStreamError(message);
        setStreamState("error");
        cancelRawPolling();
        es?.close();
      });

      es.onerror = () => {
        if (epoch !== turnEpochRef.current) {
          return;
        }
        if (
          doneFromSseRef.current ||
          streamStateRef.current === "done" ||
          streamStateRef.current === "error"
        ) {
          es?.close();
          return;
        }
        // Keep `lastSeqRef.current` intact so browser reconnect replay deduplicates!
        setStreamState("reconnecting");
      };
    }

    return () => {
      turnEpochRef.current += 1;
      metaController.abort();
      cancelRawPolling();
      es?.close();
    };
  }, [turnId, applyRestMetadata, cancelRawPolling, fetchRawOnce]);

  // 2. Manage Raw Log toggle & throttled live refresh (~1.5s non-overlapping).
  useEffect(() => {
    const epoch = turnEpochRef.current;
    if (!showRaw) {
      cancelRawPolling();
      return;
    }

    const isActive =
      streamStateRef.current !== "done" &&
      streamStateRef.current !== "error" &&
      !doneFromSseRef.current &&
      turnRunRef.current?.ended_at == null;

    fetchRawOnce(epoch, isActive);

    return () => {
      cancelRawPolling();
    };
  }, [showRaw, turnId, cancelRawPolling, fetchRawOnce]);

  // Close drawer on Escape key.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  const isLive =
    streamState !== "done" &&
    streamState !== "error" &&
    turnRun?.ended_at == null;
  const nowMs = useNowTick(isLive);

  const coalesced = useMemo(() => coalesceTurnEvents(rawEvents), [rawEvents]);

  // Auto-scroll follow when new entries or raw log content arrive.
  useEffect(() => {
    if (!followScroll) {
      return;
    }
    const el = bodyRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, [followScroll, coalesced.entries.length, rawEvents.length, rawLog, showRaw]);

  const handleScroll = () => {
    const el = bodyRef.current;
    if (!el) {
      return;
    }
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    setFollowScroll(distance < 60);
  };

  const effectiveModel = turnRun?.model ?? coalesced.model;
  const effectiveRunner = turnRun?.runner ?? coalesced.runner;
  const displayTokens =
    coalesced.usage?.total_tokens ?? turnRun?.total_tokens ?? null;
  const displayIn =
    coalesced.usage?.input_tokens ?? turnRun?.input_tokens ?? null;
  const displayOut =
    coalesced.usage?.output_tokens ?? turnRun?.output_tokens ?? null;

  return (
    <div
      className="drawer-overlay"
      role="dialog"
      aria-modal="true"
      aria-label={`Turn Inspector ${turnId}`}
      data-testid="turn-inspector"
    >
      <div className="drawer-backdrop" onClick={onClose} />
      <div className="drawer drawer--wide">
        <header className="drawer__header">
          <div className="drawer__title-group">
            <div className="drawer__title-row">
              {isLive ? (
                <Radio size={15} className="live-agent-pill__icon" />
              ) : (
                <Terminal size={15} />
              )}
              <h2 className="drawer__title">
                {turnRun ? turnRun.actor : "Turn Run"}
              </h2>
              <span className="mono drawer__id">{turnId}</span>
              <span
                className={`pill ${
                  isLive
                    ? "pill--sky"
                    : turnRun?.exit_code && turnRun.exit_code !== 0
                      ? "pill--rose"
                      : streamState === "error"
                        ? "pill--rose"
                        : "pill--emerald"
                }`}
                data-testid="turn-stream-state"
              >
                {streamState === "reconnecting"
                  ? "reconnecting"
                  : streamState === "error"
                    ? "error"
                    : isLive
                      ? "live"
                      : turnRun?.exit_code !== null &&
                          turnRun?.exit_code !== undefined
                        ? `exit ${turnRun.exit_code}`
                        : "completed"}
              </span>
            </div>

            <div className="drawer__meta-strip">
              {effectiveRunner && (
                <span className="stat-chip mono">
                  {effectiveRunner}
                  {effectiveModel ? ` · ${effectiveModel}` : ""}
                </span>
              )}
              {turnRun?.override_scope && (
                <span
                  className="stat-chip mono"
                  data-testid="turn-override-scope"
                >
                  override: {turnRun.override_scope}
                </span>
              )}
              <span className="stat-chip mono">
                <Clock size={12} />
                {isLive && turnRun?.started_at
                  ? formatElapsedSince(turnRun.started_at, nowMs)
                  : formatDuration(turnRun?.duration_ms)}
              </span>
              <span
                className="stat-chip mono"
                data-testid="turn-usage-tokens"
                title={
                  displayIn !== null || displayOut !== null
                    ? `in ${formatTokens(displayIn)} · out ${formatTokens(displayOut)}`
                    : "Token usage"
                }
              >
                <Cpu size={12} />
                {formatTokens(displayTokens)} tok
              </span>
            </div>
          </div>

          <div className="drawer__controls">
            <button
              type="button"
              className={`btn btn--sm ${showRaw ? "btn--primary" : "btn--ghost"}`}
              onClick={() => setShowRaw((v) => !v)}
              aria-pressed={showRaw}
              data-testid="turn-raw-toggle"
            >
              <FileCode2 size={14} />
              <span>Raw Log</span>
            </button>
            <button
              type="button"
              className="icon-btn"
              onClick={onClose}
              aria-label="Close turn inspector"
            >
              <X size={16} />
            </button>
          </div>
        </header>

        {(streamError || metadataError) && (
          <div className="error-banner" role="alert">
            <AlertTriangle size={14} />
            <span>{streamError || metadataError}</span>
          </div>
        )}

        <div
          ref={bodyRef}
          className="drawer__body turn-body"
          onScroll={handleScroll}
          data-testid="turn-inspector-body"
        >
          {showRaw ? (
            transcriptAvailable === false ? (
              <div
                className="empty-state"
                data-testid="turn-transcript-unavailable"
              >
                Transcript file is unavailable for this turn run.
              </div>
            ) : rawLog !== null ? (
              <pre className="raw-log" data-testid="turn-raw-log">
                {rawLog || "(transcript file is empty)"}
              </pre>
            ) : rawLoading ? (
              <div className="empty-state">Loading raw transcript...</div>
            ) : (
              <div className="empty-state">No raw transcript output yet.</div>
            )
          ) : coalesced.entries.length === 0 ? (
            transcriptAvailable === false ? (
              <div
                className="empty-state"
                data-testid="turn-transcript-unavailable"
              >
                Transcript file is unavailable for this turn run.
              </div>
            ) : isLive ? (
              <div className="empty-state">
                Waiting for live runner output...
              </div>
            ) : (
              <div className="empty-state">
                No structured activity events recorded for this turn.
              </div>
            )
          ) : (
            <div className="turn-timeline" data-testid="turn-timeline">
              {coalesced.entries.map((entry) => {
                switch (entry.kind) {
                  case "init":
                    return (
                      <div key={entry.id} className="turn-entry turn-entry--init">
                        <span className="mono">
                          session started · {entry.runner}
                          {entry.model ? ` (${entry.model})` : ""}
                        </span>
                      </div>
                    );
                  case "thinking":
                    return <ThinkingBlock key={entry.id} text={entry.text} />;
                  case "assistant_text":
                    return (
                      <div
                        key={entry.id}
                        className="turn-entry turn-entry--text"
                        data-testid="turn-assistant-text"
                      >
                        <MarkdownBody
                          content={entry.text}
                          highlightMentions={false}
                        />
                      </div>
                    );
                  case "tool_call":
                    return <ToolCallBlock key={entry.id} entry={entry} />;
                  case "tool_result":
                    return (
                      <StandaloneToolResultBlock key={entry.id} entry={entry} />
                    );
                  case "stderr":
                    return (
                      <div
                        key={entry.id}
                        className="turn-entry turn-entry--stderr"
                      >
                        <div className="turn-entry__sublabel">stderr</div>
                        <pre className="turn-entry__pre">{entry.text}</pre>
                      </div>
                    );
                  case "result":
                    return (
                      <div
                        key={entry.id}
                        className={`turn-entry turn-entry--result${
                          entry.is_error ? " turn-entry--error" : ""
                        }`}
                      >
                        <div className="turn-entry__result-head">
                          {entry.is_error ? (
                            <XCircle size={14} />
                          ) : (
                            <CheckCircle2 size={14} />
                          )}
                          <span>
                            Result: {entry.status || (entry.is_error ? "error" : "ok")}
                          </span>
                          {entry.duration_ms != null && (
                            <span className="mono">
                              {formatDuration(entry.duration_ms)}
                            </span>
                          )}
                        </div>
                        {entry.text && (
                          <div className="turn-entry__result-body">
                            <MarkdownBody
                              content={entry.text}
                              highlightMentions={false}
                            />
                          </div>
                        )}
                      </div>
                    );
                  case "raw":
                    return (
                      <div key={entry.id} className="turn-entry turn-entry--raw">
                        <pre className="turn-entry__pre">{entry.text}</pre>
                      </div>
                    );
                }
              })}
            </div>
          )}
        </div>

        {!followScroll && (
          <button
            type="button"
            className="follow-fab"
            onClick={() => {
              setFollowScroll(true);
              if (bodyRef.current) {
                bodyRef.current.scrollTop = bodyRef.current.scrollHeight;
              }
            }}
          >
            <ArrowDown size={13} />
            <span>Resume follow</span>
          </button>
        )}
      </div>
    </div>
  );
}
