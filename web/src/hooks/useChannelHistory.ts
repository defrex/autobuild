import { useCallback, useEffect, useRef, useState } from "react";
import {
  ackChannel,
  fetchAllChannelMessages,
  isAbortError,
  postChannelMessage,
} from "../api/client";
import type { Channel, ConnectionStatus, Message } from "../api/types";
import { mergeMessagesById } from "../utils/messages";
import type { BoardUpdateListener, MessageListener } from "./useBoardSync";

const CATCHUP_COALESCE_MS = 100;
const ACK_DEBOUNCE_MS = 200;
const RETRY_BACKOFF_MS = [1000, 2000, 5000, 10000];

function normalizePinnedSummary(
  summary: string | null | undefined,
): string | null {
  if (typeof summary !== "string") {
    return null;
  }
  return summary.trim().length > 0 ? summary : null;
}

export interface UseChannelHistoryOptions {
  channelId: string;
  connectionStatus: ConnectionStatus;
  openSeq: number;
  subscribeMessages: (listener: MessageListener) => () => void;
  subscribeBoardUpdates?: (listener: BoardUpdateListener) => () => void;
  onAcked?: (
    channelId: string,
    lastReadMessageId: number,
    unreadCount: number,
  ) => void;
  pageSize?: number;
}

export interface UseChannelHistoryResult {
  channel: Channel | null;
  pinnedSummary: string | null;
  messages: Message[];
  initialLastReadId: number | null;
  historyCoveredUpToId: number;
  loading: boolean;
  hydrated: boolean;
  resyncPending: boolean;
  error: string | null;
  sendMessage: (
    body: string,
    threadId?: number,
    explicitChannelId?: string,
  ) => Promise<Message>;
  retrySync: () => void;
}

/**
 * Gap-safe per-channel message hydration, reconnect catch-up, and explicit
 * watermark-bounded read-cursor acknowledgement controller.
 *
 * Invariants (plan #286 + review #288):
 * 1. `historyCoveredUpToId` advances EXCLUSIVELY via completed oldest-first
 *    REST pages — NEVER via SSE `message` arrivals or confirmed `POST` bodies.
 * 2. Catch-up always resumes from `since = historyCoveredUpToId` (0 before
 *    hydration), merging pages with concurrent SSE/POST arrivals via
 *    `mergeMessagesById`.
 * 3. `dirtyGen` / `cleanGen` generations preserve pending catch-up across
 *    in-flight hydrations, mid-hydration SSE `open`, and transient REST errors
 *    with bounded backoff retries.
 * 4. Acknowledgements are gated whenever `!hydrated || resyncPending ||
 *    catchUpInFlight || connectionStatus is reconnecting/offline || tab hidden`,
 *    strictly bounded to `{ last_message_id: historyCoveredUpToId }`,
 *    revalidated on debounce fire against `channelEpoch`, cancelled on
 *    navigation/disconnect/dirty transitions, and serialized per channel epoch.
 */
export function useChannelHistory({
  channelId,
  connectionStatus,
  openSeq,
  subscribeMessages,
  subscribeBoardUpdates,
  onAcked,
  pageSize,
}: UseChannelHistoryOptions): UseChannelHistoryResult {
  const [channel, setChannel] = useState<Channel | null>(null);
  const [pinnedSummary, setPinnedSummary] = useState<string | null>(null);
  const [messages, setMessages] = useState<Message[]>([]);
  const [initialLastReadId, setInitialLastReadId] = useState<number | null>(
    null,
  );
  const [historyCoveredUpToId, setHistoryCoveredUpToId] = useState(0);
  const [loading, setLoading] = useState(true);
  const [hydrated, setHydrated] = useState(false);
  const [resyncPending, setResyncPending] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const channelIdRef = useRef(channelId);
  channelIdRef.current = channelId;

  const pageSizeRef = useRef(pageSize);
  pageSizeRef.current = pageSize;

  const connectionStatusRef = useRef(connectionStatus);
  connectionStatusRef.current = connectionStatus;

  const onAckedRef = useRef(onAcked);
  onAckedRef.current = onAcked;

  // Monotonic per-channel epoch; incremented on every channelId change or unmount.
  const epochRef = useRef(0);
  const lastHandledOpenSeqRef = useRef(openSeq);

  // Gap-safe coverage & generation tracking refs.
  const historyCoveredUpToIdRef = useRef(0);
  const hydratedRef = useRef(false);
  const dirtyGenRef = useRef(1);
  const cleanGenRef = useRef(0);
  const catchUpInFlightRef = useRef(false);
  const initialCursorCapturedRef = useRef(false);
  const retryAttemptRef = useRef(0);

  // Ack tracking & serialization refs.
  const highestAckedIdRef = useRef(0);
  const ackInFlightRef = useRef(false);

  // Timers & AbortControllers.
  const catchUpAbortRef = useRef<AbortController | null>(null);
  const ackAbortRef = useRef<AbortController | null>(null);
  const coalesceTimerRef = useRef<number | null>(null);
  const retryTimerRef = useRef<number | null>(null);
  const ackTimerRef = useRef<number | null>(null);

  const cancelAckTimer = useCallback(() => {
    if (ackTimerRef.current !== null) {
      window.clearTimeout(ackTimerRef.current);
      ackTimerRef.current = null;
    }
  }, []);

  const cancelCoalesceTimer = useCallback(() => {
    if (coalesceTimerRef.current !== null) {
      window.clearTimeout(coalesceTimerRef.current);
      coalesceTimerRef.current = null;
    }
  }, []);

  const cancelRetryTimer = useCallback(() => {
    if (retryTimerRef.current !== null) {
      window.clearTimeout(retryTimerRef.current);
      retryTimerRef.current = null;
    }
  }, []);

  const isAckEligible = useCallback((expectedEpoch: number): boolean => {
    if (expectedEpoch !== epochRef.current) {
      return false;
    }
    if (!hydratedRef.current) {
      return false;
    }
    if (cleanGenRef.current < dirtyGenRef.current) {
      return false;
    }
    if (catchUpInFlightRef.current) {
      return false;
    }
    const status = connectionStatusRef.current;
    if (status === "reconnecting" || status === "offline") {
      return false;
    }
    if (
      typeof document !== "undefined" &&
      document.visibilityState !== "visible"
    ) {
      return false;
    }
    if (historyCoveredUpToIdRef.current <= highestAckedIdRef.current) {
      return false;
    }
    return true;
  }, []);

  const scheduleAckIfEligible = useCallback(() => {
    const scheduledEpoch = epochRef.current;
    if (!isAckEligible(scheduledEpoch)) {
      cancelAckTimer();
      return;
    }
    // Serialize acks: if one is already in flight, it will re-evaluate upon completion.
    if (ackInFlightRef.current) {
      return;
    }

    cancelAckTimer();
    ackTimerRef.current = window.setTimeout(() => {
      ackTimerRef.current = null;
      // Revalidate eligibility AND epoch at actual fire time (#288).
      if (!isAckEligible(scheduledEpoch) || ackInFlightRef.current) {
        return;
      }

      const targetId = historyCoveredUpToIdRef.current;
      const targetChannel = channelIdRef.current;
      if (targetId <= highestAckedIdRef.current) {
        return;
      }

      ackInFlightRef.current = true;
      const controller = new AbortController();
      ackAbortRef.current = controller;

      ackChannel(targetChannel, targetId, controller.signal)
        .then((res) => {
          if (scheduledEpoch !== epochRef.current || controller.signal.aborted) {
            return;
          }
          highestAckedIdRef.current = Math.max(
            highestAckedIdRef.current,
            targetId,
            res.last_read_message_id,
          );
          onAckedRef.current?.(
            targetChannel,
            res.last_read_message_id,
            res.unread_count,
          );
        })
        .catch((err) => {
          if (scheduledEpoch !== epochRef.current || isAbortError(err)) {
            return;
          }
          // Non-fatal: leave highestAckedIdRef unchanged so future activity can retry.
        })
        .finally(() => {
          if (ackAbortRef.current === controller) {
            ackAbortRef.current = null;
          }
          if (scheduledEpoch !== epochRef.current) {
            return;
          }
          ackInFlightRef.current = false;
          // If historyCoveredUpToId advanced while this ack was in flight, schedule next.
          scheduleAckIfEligible();
        });
    }, ACK_DEBOUNCE_MS);
  }, [cancelAckTimer, isAckEligible]);

  const runCatchUpRef = useRef<() => void>(() => {});

  const runCatchUp = useCallback(() => {
    if (catchUpInFlightRef.current) {
      return;
    }
    if (dirtyGenRef.current <= cleanGenRef.current) {
      setResyncPending(false);
      scheduleAckIfEligible();
      return;
    }

    cancelCoalesceTimer();
    cancelRetryTimer();
    cancelAckTimer();

    const epoch = epochRef.current;
    const targetGen = dirtyGenRef.current;
    const startCursor = historyCoveredUpToIdRef.current;
    const activeChannelId = channelIdRef.current;

    catchUpInFlightRef.current = true;
    setResyncPending(true);

    const controller = new AbortController();
    catchUpAbortRef.current = controller;

    fetchAllChannelMessages(activeChannelId, {
      since: startCursor,
      pageSize: pageSizeRef.current,
      signal: controller.signal,
      onPage: (page, meta) => {
        if (epoch !== epochRef.current || controller.signal.aborted) {
          return;
        }
        setChannel(meta.channel);
        setPinnedSummary(normalizePinnedSummary(meta.pinned_summary));

        if (!initialCursorCapturedRef.current) {
          initialCursorCapturedRef.current = true;
          setInitialLastReadId(meta.last_read_message_id);
          highestAckedIdRef.current = Math.max(
            highestAckedIdRef.current,
            meta.last_read_message_id,
          );
        }

        if (page.length > 0) {
          setMessages((prev) => mergeMessagesById(prev, page));
        }

        if (meta.coveredUpToId > historyCoveredUpToIdRef.current) {
          historyCoveredUpToIdRef.current = meta.coveredUpToId;
          setHistoryCoveredUpToId(meta.coveredUpToId);
        }
      },
    })
      .then((result) => {
        if (epoch !== epochRef.current || controller.signal.aborted) {
          return;
        }
        if (result.coveredUpToId > historyCoveredUpToIdRef.current) {
          historyCoveredUpToIdRef.current = result.coveredUpToId;
          setHistoryCoveredUpToId(result.coveredUpToId);
        }
        hydratedRef.current = true;
        cleanGenRef.current = Math.max(cleanGenRef.current, targetGen);
        retryAttemptRef.current = 0;
        catchUpInFlightRef.current = false;
        if (catchUpAbortRef.current === controller) {
          catchUpAbortRef.current = null;
        }

        setHydrated(true);
        setLoading(false);
        setError(null);

        if (dirtyGenRef.current > cleanGenRef.current) {
          // Another trigger (SSE `open` or uncovered message) arrived mid-fetch;
          // immediately run another catch-up pass from updated coverage watermark.
          setResyncPending(true);
          runCatchUpRef.current();
        } else {
          setResyncPending(false);
          scheduleAckIfEligible();
        }
      })
      .catch((err) => {
        if (epoch !== epochRef.current || isAbortError(err)) {
          return;
        }
        catchUpInFlightRef.current = false;
        if (catchUpAbortRef.current === controller) {
          catchUpAbortRef.current = null;
        }
        // Keep cleanGenRef unchanged -> resyncPending stays true and acks remain gated!
        setLoading(false);
        setResyncPending(true);
        setError(
          err instanceof Error
            ? err.message
            : "Failed to sync channel messages",
        );

        const delay =
          RETRY_BACKOFF_MS[
            Math.min(retryAttemptRef.current, RETRY_BACKOFF_MS.length - 1)
          ];
        retryAttemptRef.current = Math.min(
          retryAttemptRef.current + 1,
          RETRY_BACKOFF_MS.length - 1,
        );
        cancelRetryTimer();
        retryTimerRef.current = window.setTimeout(() => {
          retryTimerRef.current = null;
          if (epoch === epochRef.current) {
            runCatchUpRef.current();
          }
        }, delay);
      });
  }, [
    cancelAckTimer,
    cancelCoalesceTimer,
    cancelRetryTimer,
    scheduleAckIfEligible,
  ]);

  runCatchUpRef.current = runCatchUp;

  const markDirtyAndSchedule = useCallback(
    (immediate: boolean) => {
      dirtyGenRef.current += 1;
      setResyncPending(true);
      // Cancel any pending ack timer on dirty transition (#288).
      cancelAckTimer();

      if (immediate) {
        retryAttemptRef.current = 0;
        cancelRetryTimer();
        cancelCoalesceTimer();
        runCatchUpRef.current();
        return;
      }

      if (catchUpInFlightRef.current) {
        // In-flight catch-up will re-run automatically because dirtyGen > cleanGen.
        return;
      }

      if (coalesceTimerRef.current === null) {
        const epoch = epochRef.current;
        coalesceTimerRef.current = window.setTimeout(() => {
          coalesceTimerRef.current = null;
          if (epoch === epochRef.current) {
            runCatchUpRef.current();
          }
        }, CATCHUP_COALESCE_MS);
      }
    },
    [cancelAckTimer, cancelCoalesceTimer, cancelRetryTimer],
  );

  // 1. Reset completely and hydrate on channelId change (and clean up on unmount).
  useEffect(() => {
    epochRef.current += 1;
    cancelCoalesceTimer();
    cancelRetryTimer();
    cancelAckTimer();
    catchUpAbortRef.current?.abort();
    catchUpAbortRef.current = null;
    ackAbortRef.current?.abort();
    ackAbortRef.current = null;

    historyCoveredUpToIdRef.current = 0;
    hydratedRef.current = false;
    dirtyGenRef.current = 1;
    cleanGenRef.current = 0;
    catchUpInFlightRef.current = false;
    initialCursorCapturedRef.current = false;
    retryAttemptRef.current = 0;
    highestAckedIdRef.current = 0;
    ackInFlightRef.current = false;

    setChannel(null);
    setPinnedSummary(null);
    setMessages([]);
    setInitialLastReadId(null);
    setHistoryCoveredUpToId(0);
    setLoading(true);
    setHydrated(false);
    setResyncPending(true);
    setError(null);

    runCatchUpRef.current();

    return () => {
      epochRef.current += 1;
      cancelCoalesceTimer();
      cancelRetryTimer();
      cancelAckTimer();
      catchUpAbortRef.current?.abort();
      catchUpAbortRef.current = null;
      ackAbortRef.current?.abort();
      ackAbortRef.current = null;
      catchUpInFlightRef.current = false;
      ackInFlightRef.current = false;
    };
  }, [channelId, cancelAckTimer, cancelCoalesceTimer, cancelRetryTimer]);

  // 2. React to SSE `open` (initial connect + reconnect): always mark dirty and catch up immediately.
  useEffect(() => {
    if (openSeq === lastHandledOpenSeqRef.current) {
      return;
    }
    lastHandledOpenSeqRef.current = openSeq;
    markDirtyAndSchedule(true);
  }, [openSeq, markDirtyAndSchedule]);

  // 3. React to connection status drops: immediately cancel pending ack timers and keep acks gated.
  useEffect(() => {
    if (connectionStatus === "reconnecting" || connectionStatus === "offline") {
      dirtyGenRef.current += 1;
      setResyncPending(true);
      cancelAckTimer();
    } else if (connectionStatus === "live") {
      scheduleAckIfEligible();
    }
  }, [connectionStatus, cancelAckTimer, scheduleAckIfEligible]);

  // 4. Subscribe to live SSE `message` events for this channel.
  useEffect(() => {
    return subscribeMessages((msg) => {
      if (msg.channel_id !== channelIdRef.current) {
        return;
      }
      // Display immediately, but DO NOT advance `historyCoveredUpToId`!
      setMessages((prev) => mergeMessagesById(prev, [msg]));
      if (msg.id > historyCoveredUpToIdRef.current) {
        markDirtyAndSchedule(false);
      }
    });
  }, [subscribeMessages, markDirtyAndSchedule]);

  // 4b. Subscribe to `board_update` channel metadata events (e.g. `pinned_summary`
  // updates/clears) and trigger coalesced gap-safe catch-up for the open channel.
  useEffect(() => {
    if (!subscribeBoardUpdates) {
      return;
    }
    return subscribeBoardUpdates((event) => {
      if (event.reasons.includes("channels")) {
        markDirtyAndSchedule(false);
      }
    });
  }, [subscribeBoardUpdates, markDirtyAndSchedule]);

  // 5. Re-evaluate / cancel ack timer on tab visibility changes.
  useEffect(() => {
    const onVisibilityChange = () => {
      if (document.visibilityState === "visible") {
        scheduleAckIfEligible();
      } else {
        cancelAckTimer();
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  }, [cancelAckTimer, scheduleAckIfEligible]);

  // 6. Post as `user` without advancing `historyCoveredUpToId` directly.
  const sendMessage = useCallback(
    async (
      body: string,
      threadId?: number,
      explicitChannelId?: string,
    ): Promise<Message> => {
      const targetChannel = explicitChannelId ?? channelIdRef.current;
      const postEpoch = epochRef.current;
      const created = await postChannelMessage(targetChannel, body, threadId);

      if (
        postEpoch === epochRef.current &&
        targetChannel === channelIdRef.current
      ) {
        setMessages((prev) => mergeMessagesById(prev, [created]));
        // Do NOT advance `historyCoveredUpToId`; mark dirty so REST catch-up
        // fills any lower-ID gap before acking.
        if (created.id > historyCoveredUpToIdRef.current) {
          markDirtyAndSchedule(false);
        }
      }
      return created;
    },
    [markDirtyAndSchedule],
  );

  const retrySync = useCallback(() => {
    markDirtyAndSchedule(true);
  }, [markDirtyAndSchedule]);

  return {
    channel,
    pinnedSummary,
    messages,
    initialLastReadId,
    historyCoveredUpToId,
    loading,
    hydrated,
    resyncPending,
    error,
    sendMessage,
    retrySync,
  };
}
