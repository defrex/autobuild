import { useCallback, useEffect, useRef, useState } from "react";
import { fetchOverview, isAbortError } from "../api/client";
import type {
  BoardUpdateEvent,
  ConnectionStatus,
  Message,
  OverviewResponse,
  TurnRun,
} from "../api/types";

const RECONNECT_BACKOFF_MS = [1000, 2000, 5000, 10000];
const OVERVIEW_DEBOUNCE_MS = 150;

export type MessageListener = (msg: Message) => void;
export type TurnUpdateListener = (run: TurnRun) => void;
export type BoardUpdateListener = (event: BoardUpdateEvent) => void;

export interface UseBoardSyncResult {
  overview: OverviewResponse | null;
  loading: boolean;
  error: string | null;
  connectionStatus: ConnectionStatus;
  openSeq: number;
  refreshOverview: () => void;
  applyChannelAck: (
    channelId: string,
    lastReadMessageId: number,
    unreadCount: number,
  ) => void;
  subscribeMessages: (listener: MessageListener) => () => void;
  subscribeTurnUpdates: (listener: TurnUpdateListener) => () => void;
  subscribeBoardUpdates: (listener: BoardUpdateListener) => () => void;
}

export function useBoardSync(): UseBoardSyncResult {
  const [overview, setOverview] = useState<OverviewResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [connectionStatus, setConnectionStatus] =
    useState<ConnectionStatus>("connecting");
  const [openSeq, setOpenSeq] = useState(0);

  const overviewReqIdRef = useRef(0);
  const overviewAbortRef = useRef<AbortController | null>(null);
  const overviewDebounceRef = useRef<number | null>(null);

  const messageListenersRef = useRef(new Set<MessageListener>());
  const turnListenersRef = useRef(new Set<TurnUpdateListener>());
  const boardListenersRef = useRef(new Set<BoardUpdateListener>());

  const loadOverviewNow = useCallback(() => {
    overviewAbortRef.current?.abort();
    const controller = new AbortController();
    overviewAbortRef.current = controller;
    const reqId = ++overviewReqIdRef.current;

    fetchOverview(controller.signal)
      .then((data) => {
        if (reqId !== overviewReqIdRef.current || controller.signal.aborted) {
          return;
        }
        setOverview(data);
        setLoading(false);
        setError(null);
      })
      .catch((err) => {
        if (reqId !== overviewReqIdRef.current || isAbortError(err)) {
          return;
        }
        setLoading(false);
        setError(err instanceof Error ? err.message : "Failed to load overview");
      });
  }, []);

  const scheduleOverviewRefresh = useCallback(() => {
    if (overviewDebounceRef.current !== null) {
      window.clearTimeout(overviewDebounceRef.current);
    }
    overviewDebounceRef.current = window.setTimeout(() => {
      overviewDebounceRef.current = null;
      loadOverviewNow();
    }, OVERVIEW_DEBOUNCE_MS);
  }, [loadOverviewNow]);

  const applyChannelAck = useCallback(
    (channelId: string, _lastReadMessageId: number, unreadCount: number) => {
      setOverview((prev) => {
        if (!prev) {
          return prev;
        }
        return {
          ...prev,
          channels: prev.channels.map((ch) => {
            if (ch.id !== channelId) {
              return ch;
            }
            const nextUnread = Math.max(0, unreadCount);
            const nextMention = nextUnread === 0 ? 0 : ch.mention_count;
            const reasons: ("escalation" | "merge" | "mention")[] = [];
            if (ch.id === "escalations" && nextUnread > 0) {
              reasons.push("escalation");
            }
            if (ch.id === "merges" && nextUnread > 0) {
              reasons.push("merge");
            }
            if (nextMention > 0) {
              reasons.push("mention");
            }
            return {
              ...ch,
              unread_count: nextUnread,
              mention_count: nextMention,
              attention: reasons.length > 0,
              attention_reasons: reasons,
            };
          }),
        };
      });
    },
    [],
  );

  const subscribeMessages = useCallback((listener: MessageListener) => {
    messageListenersRef.current.add(listener);
    return () => {
      messageListenersRef.current.delete(listener);
    };
  }, []);

  const subscribeTurnUpdates = useCallback((listener: TurnUpdateListener) => {
    turnListenersRef.current.add(listener);
    return () => {
      turnListenersRef.current.delete(listener);
    };
  }, []);

  const subscribeBoardUpdates = useCallback((listener: BoardUpdateListener) => {
    boardListenersRef.current.add(listener);
    return () => {
      boardListenersRef.current.delete(listener);
    };
  }, []);

  useEffect(() => {
    let disposed = false;
    let es: EventSource | null = null;
    let reconnectTimer: number | null = null;
    let backoffIdx = 0;

    // Kick off initial overview load right away while SSE opens.
    loadOverviewNow();

    const clearReconnectTimer = () => {
      if (reconnectTimer !== null) {
        window.clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
    };

    const scheduleReconnect = () => {
      if (disposed) {
        return;
      }
      if (es) {
        es.close();
        es = null;
      }
      setConnectionStatus(
        typeof navigator !== "undefined" && navigator.onLine === false
          ? "offline"
          : "reconnecting",
      );
      clearReconnectTimer();
      const delay =
        RECONNECT_BACKOFF_MS[
          Math.min(backoffIdx, RECONNECT_BACKOFF_MS.length - 1)
        ];
      backoffIdx = Math.min(backoffIdx + 1, RECONNECT_BACKOFF_MS.length - 1);
      reconnectTimer = window.setTimeout(() => {
        reconnectTimer = null;
        connect();
      }, delay);
    };

    const connect = () => {
      if (disposed) {
        return;
      }
      if (typeof EventSource === "undefined") {
        setConnectionStatus("offline");
        return;
      }

      const source = new EventSource("/api/events");
      es = source;

      // Resync on EVERY `open` (including initial connection) because `/api/events`
      // baselines before returning headers and does not replay missed board messages.
      source.addEventListener("open", () => {
        if (disposed || es !== source) {
          return;
        }
        backoffIdx = 0;
        clearReconnectTimer();
        setConnectionStatus("live");
        loadOverviewNow();
        setOpenSeq((seq) => seq + 1);
      });

      source.addEventListener("message", (ev) => {
        if (disposed || es !== source) {
          return;
        }
        try {
          const msg = JSON.parse((ev as MessageEvent<string>).data) as Message;
          for (const listener of messageListenersRef.current) {
            listener(msg);
          }
        } catch {
          // Ignore malformed SSE payload.
        }
      });

      source.addEventListener("turn_update", (ev) => {
        if (disposed || es !== source) {
          return;
        }
        try {
          const run = JSON.parse((ev as MessageEvent<string>).data) as TurnRun;
          setOverview((prev) => {
            if (!prev) {
              return prev;
            }
            const remaining = prev.active_turn_runs.filter((r) => r.id !== run.id);
            const nextActive =
              run.ended_at === null
                ? [...remaining, run].sort((a, b) =>
                    a.started_at.localeCompare(b.started_at),
                  )
                : remaining;
            return {
              ...prev,
              active_turn_runs: nextActive,
            };
          });
          for (const listener of turnListenersRef.current) {
            listener(run);
          }
        } catch {
          // Ignore malformed SSE payload.
        }
      });

      source.addEventListener("board_update", (ev) => {
        if (disposed || es !== source) {
          return;
        }
        try {
          const update = JSON.parse(
            (ev as MessageEvent<string>).data,
          ) as BoardUpdateEvent;
          scheduleOverviewRefresh();
          for (const listener of boardListenersRef.current) {
            listener(update);
          }
        } catch {
          // Ignore malformed SSE payload.
        }
      });

      source.addEventListener("stream_error", () => {
        if (disposed || es !== source) {
          return;
        }
        scheduleReconnect();
      });

      source.onerror = () => {
        if (disposed || es !== source) {
          return;
        }
        // Close and run our deterministic bounded backoff reconnect so state
        // cleanly transitions to `reconnecting` and fires `open` on recovery.
        scheduleReconnect();
      };
    };

    connect();

    const onOffline = () => {
      if (!disposed) {
        setConnectionStatus("offline");
      }
    };
    const onOnline = () => {
      if (!disposed && !es) {
        backoffIdx = 0;
        clearReconnectTimer();
        connect();
      }
    };
    window.addEventListener("offline", onOffline);
    window.addEventListener("online", onOnline);

    return () => {
      disposed = true;
      window.removeEventListener("offline", onOffline);
      window.removeEventListener("online", onOnline);
      clearReconnectTimer();
      if (overviewDebounceRef.current !== null) {
        window.clearTimeout(overviewDebounceRef.current);
        overviewDebounceRef.current = null;
      }
      overviewAbortRef.current?.abort();
      if (es) {
        es.close();
        es = null;
      }
    };
  }, [loadOverviewNow, scheduleOverviewRefresh]);

  return {
    overview,
    loading,
    error,
    connectionStatus,
    openSeq,
    refreshOverview: loadOverviewNow,
    applyChannelAck,
    subscribeMessages,
    subscribeTurnUpdates,
    subscribeBoardUpdates,
  };
}
