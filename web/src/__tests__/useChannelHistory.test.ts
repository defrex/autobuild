import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BoardUpdateEvent,
  Channel,
  ConnectionStatus,
  Message,
} from "../api/types";
import type { BoardUpdateListener, MessageListener } from "../hooks/useBoardSync";
import { useChannelHistory } from "../hooks/useChannelHistory";

function makeChannel(id: string): Channel {
  return {
    id,
    kind: id.startsWith("build-") ? "build" : "repo",
    build_id: null,
    pinned_summary: null,
    created_at: "2026-01-01T00:00:00Z",
  };
}

function makeMsg(
  id: number,
  channelId = "general",
  author = "director",
): Message {
  return {
    id,
    channel_id: channelId,
    thread_id: null,
    author,
    body: `Message #${id}`,
    mentions: [],
    attachments: [],
    created_at: "2026-01-01T00:00:00Z",
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function createMessageBus() {
  const listeners = new Set<MessageListener>();
  return {
    subscribe: (fn: MessageListener) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    emit: (msg: Message) => {
      for (const fn of listeners) {
        fn(msg);
      }
    },
  };
}

function createBoardBus() {
  const listeners = new Set<BoardUpdateListener>();
  return {
    subscribe: (fn: BoardUpdateListener) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    emit: (ev: BoardUpdateEvent) => {
      for (const fn of listeners) {
        fn(ev);
      }
    },
  };
}

async function flushMicrotasks(rounds = 6) {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
  }
}

describe("useChannelHistory (gap-safe watermark, catch-up & ack gating)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => "visible",
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("recovers missed lower-ID 101 via since=100 even when higher-ID 102 arrives via SSE/POST before catch-up, and gates acks until 101 is covered", async () => {
    const bus = createMessageBus();
    const serverMessages: Message[] = [makeMsg(99), makeMsg(100)];
    const getSinceCalls: number[] = [];
    const ackCalls: Array<{ channel: string; last_message_id: number }> = [];

    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";

        if (method === "GET" && url.includes("/messages")) {
          const parsed = new URL(url, "http://localhost");
          const since = Number(parsed.searchParams.get("since") ?? "0");
          getSinceCalls.push(since);
          const slice = serverMessages.filter((m) => m.id > since);
          return jsonResponse({
            channel: makeChannel("general"),
            pinned_summary: null,
            last_read_message_id: 98,
            messages: slice,
          });
        }

        if (method === "POST" && url.includes("/messages")) {
          const created = makeMsg(102, "general", "user");
          serverMessages.push(created);
          return jsonResponse(created, 201);
        }

        if (method === "POST" && url.includes("/ack")) {
          const body = JSON.parse(String(init?.body)) as {
            last_message_id: number;
          };
          ackCalls.push({ channel: "general", last_message_id: body.last_message_id });
          return jsonResponse({
            channel_id: "general",
            actor: "user",
            last_read_message_id: body.last_message_id,
            unread_count: 0,
          });
        }

        throw new Error(`Unexpected fetch: ${method} ${url}`);
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result, rerender } = renderHook(
      (props: {
        channelId: string;
        connectionStatus: ConnectionStatus;
        openSeq: number;
      }) =>
        useChannelHistory({
          channelId: props.channelId,
          connectionStatus: props.connectionStatus,
          openSeq: props.openSeq,
          subscribeMessages: bus.subscribe,
        }),
      {
        initialProps: {
          channelId: "general",
          connectionStatus: "live" as ConnectionStatus,
          openSeq: 1,
        },
      },
    );

    // 1. Hydrate through ID 100 and let ack debounce fire for 100.
    await act(async () => {
      await flushMicrotasks();
    });
    expect(result.current.hydrated).toBe(true);
    expect(result.current.historyCoveredUpToId).toBe(100);
    expect(result.current.messages.map((m) => m.id)).toEqual([99, 100]);

    await act(async () => {
      vi.advanceTimersByTime(250);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([{ channel: "general", last_message_id: 100 }]);

    // 2. Simulate disconnect; message 101 is persisted on the server while disconnected.
    rerender({
      channelId: "general",
      connectionStatus: "reconnecting",
      openSeq: 1,
    });
    serverMessages.push(makeMsg(101));

    // 3. Before catch-up runs, higher-ID 102 arrives via confirmed POST and SSE!
    // Block the coalesced catch-up briefly so we can inspect pre-catch-up state.
    let pendingCatchUpResolve: ((res: Response) => void) | null = null;
    const origImpl = fetchMock.getMockImplementation()!;
    fetchMock.mockImplementation(async (input, init) => {
      const url = String(input);
      const method = init?.method ?? "GET";
      if (method === "GET" && url.includes("/messages")) {
        const parsed = new URL(url, "http://localhost");
        getSinceCalls.push(Number(parsed.searchParams.get("since") ?? "0"));
        return await new Promise<Response>((resolve) => {
          pendingCatchUpResolve = resolve;
        });
      }
      return origImpl(input, init);
    });

    await act(async () => {
      await result.current.sendMessage("early post");
      bus.emit(makeMsg(102, "general", "user"));
      await flushMicrotasks();
    });

    // 102 is immediately visible, but coverage watermark MUST remain at 100!
    expect(result.current.messages.map((m) => m.id)).toEqual([99, 100, 102]);
    expect(result.current.historyCoveredUpToId).toBe(100);
    expect(result.current.resyncPending).toBe(true);

    // Even if timers advance past 200ms while catch-up is pending/reconnecting,
    // NO ack for 101 or 102 may fire!
    await act(async () => {
      vi.advanceTimersByTime(500);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([{ channel: "general", last_message_id: 100 }]);

    // 4. Reconnect completes (`live` + `openSeq: 2`). Catch-up must have requested since=100 (NOT 102)!
    rerender({
      channelId: "general",
      connectionStatus: "live",
      openSeq: 2,
    });
    await act(async () => {
      await flushMicrotasks();
    });

    // Every catch-up GET so far after initial hydration used since=100, never since=102.
    expect(getSinceCalls).toEqual([0, 100]);

    // Resolve the first in-flight catch-up returning [101, 102], and switch back to live mock
    // for the follow-up openSeq pass (which uses since=102 and returns []).
    fetchMock.mockImplementation(origImpl);
    await act(async () => {
      pendingCatchUpResolve!(
        jsonResponse({
          channel: makeChannel("general"),
          pinned_summary: null,
          last_read_message_id: 100,
          messages: [makeMsg(101), makeMsg(102, "general", "user")],
        }),
      );
      await flushMicrotasks(10);
    });

    // Missed message 101 is now recovered and displayed in order with zero duplicates!
    expect(result.current.messages.map((m) => m.id)).toEqual([99, 100, 101, 102]);
    expect(result.current.historyCoveredUpToId).toBe(102);
    expect(result.current.resyncPending).toBe(false);

    // Only now, after 101 is fetched and coverage reaches 102, does ack fire for 102.
    await act(async () => {
      vi.advanceTimersByTime(250);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([
      { channel: "general", last_message_id: 100 },
      { channel: "general", last_message_id: 102 },
    ]);
  });

  it("retains concurrent SSE arrivals during multi-page hydration and preserves mid-hydration SSE open triggers", async () => {
    const bus = createMessageBus();
    const ackCalls: number[] = [];
    const getSinceCalls: number[] = [];

    let resolvePage1: ((r: Response) => void) | null = null;
    let resolvePage2: ((r: Response) => void) | null = null;

    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";

        if (method === "GET" && url.includes("/messages")) {
          const parsed = new URL(url, "http://localhost");
          const since = Number(parsed.searchParams.get("since") ?? "0");
          getSinceCalls.push(since);

          if (since === 0) {
            return await new Promise<Response>((resolve) => {
              resolvePage1 = resolve;
            });
          }
          if (since === 2) {
            return await new Promise<Response>((resolve) => {
              resolvePage2 = resolve;
            });
          }
          if (since === 3) {
            return jsonResponse({
              channel: makeChannel("general"),
              pinned_summary: null,
              last_read_message_id: 0,
              messages: [makeMsg(4)],
            });
          }
          return jsonResponse({
            channel: makeChannel("general"),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: [],
          });
        }

        if (method === "POST" && url.includes("/ack")) {
          const body = JSON.parse(String(init?.body)) as {
            last_message_id: number;
          };
          ackCalls.push(body.last_message_id);
          return jsonResponse({
            channel_id: "general",
            actor: "user",
            last_read_message_id: body.last_message_id,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result, rerender } = renderHook(
      (props: { openSeq: number }) =>
        useChannelHistory({
          channelId: "general",
          connectionStatus: "live",
          openSeq: props.openSeq,
          subscribeMessages: bus.subscribe,
          pageSize: 2,
        }),
      { initialProps: { openSeq: 0 } },
    );

    // While page 1 is in flight, an SSE message #4 AND an SSE `open` event arrive!
    await act(async () => {
      bus.emit(makeMsg(4));
    });
    rerender({ openSeq: 1 });

    // Complete page 1 ([1, 2]) and page 2 ([3]).
    await act(async () => {
      resolvePage1!(
        jsonResponse({
          channel: makeChannel("general"),
          pinned_summary: null,
          last_read_message_id: 0,
          messages: [makeMsg(1), makeMsg(2)],
        }),
      );
      await flushMicrotasks();
    });

    await act(async () => {
      resolvePage2!(
        jsonResponse({
          channel: makeChannel("general"),
          pinned_summary: null,
          last_read_message_id: 0,
          messages: [makeMsg(3)],
        }),
      );
      await flushMicrotasks(12);
    });

    // Follow-up catch-up MUST have automatically run from since=3 due to mid-hydration open/SSE!
    expect(getSinceCalls).toEqual([0, 2, 3]);
    expect(result.current.messages.map((m) => m.id)).toEqual([1, 2, 3, 4]);
    expect(result.current.historyCoveredUpToId).toBe(4);
    expect(result.current.resyncPending).toBe(false);

    await act(async () => {
      vi.advanceTimersByTime(250);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([4]);
  });

  it("retries transient catch-up failures with backoff while keeping acks gated until clean recovery", async () => {
    const bus = createMessageBus();
    const ackCalls: number[] = [];
    let attempts = 0;

    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        if (method === "GET" && url.includes("/messages")) {
          attempts += 1;
          if (attempts === 1) {
            return jsonResponse({ error: "database busy" }, 500);
          }
          return jsonResponse({
            channel: makeChannel("general"),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: [makeMsg(10)],
          });
        }
        if (method === "POST" && url.includes("/ack")) {
          const body = JSON.parse(String(init?.body)) as {
            last_message_id: number;
          };
          ackCalls.push(body.last_message_id);
          return jsonResponse({
            channel_id: "general",
            actor: "user",
            last_read_message_id: body.last_message_id,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result } = renderHook(() =>
      useChannelHistory({
        channelId: "general",
        connectionStatus: "live",
        openSeq: 1,
        subscribeMessages: bus.subscribe,
      }),
    );

    await act(async () => {
      await flushMicrotasks();
    });
    expect(result.current.error).toContain("database busy");
    expect(result.current.resyncPending).toBe(true);
    expect(ackCalls).toEqual([]);

    // Advance past 1000ms first backoff retry.
    await act(async () => {
      vi.advanceTimersByTime(1050);
      await flushMicrotasks();
    });
    expect(attempts).toBe(2);
    expect(result.current.error).toBeNull();
    expect(result.current.resyncPending).toBe(false);
    expect(result.current.historyCoveredUpToId).toBe(10);

    await act(async () => {
      vi.advanceTimersByTime(250);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([10]);
  });

  it("cancels pending debounced ack when interrupted by navigation or disconnect (#288)", async () => {
    const bus = createMessageBus();
    const ackCalls: Array<{ url: string; last_message_id: number }> = [];

    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        if (method === "GET" && url.includes("/channels/chan-a/messages")) {
          return jsonResponse({
            channel: makeChannel("chan-a"),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: [makeMsg(50, "chan-a")],
          });
        }
        if (method === "GET" && url.includes("/channels/chan-b/messages")) {
          return jsonResponse({
            channel: makeChannel("chan-b"),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: [],
          });
        }
        if (method === "POST" && url.includes("/ack")) {
          const body = JSON.parse(String(init?.body)) as {
            last_message_id: number;
          };
          ackCalls.push({ url, last_message_id: body.last_message_id });
          return jsonResponse({
            channel_id: "chan-a",
            actor: "user",
            last_read_message_id: body.last_message_id,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    // Case A: Interrupted by navigation before 200ms debounce fires.
    const navHook = renderHook(
      (props: { channelId: string; status: ConnectionStatus }) =>
        useChannelHistory({
          channelId: props.channelId,
          connectionStatus: props.status,
          openSeq: 1,
          subscribeMessages: bus.subscribe,
        }),
      {
        initialProps: {
          channelId: "chan-a",
          status: "live" as ConnectionStatus,
        },
      },
    );

    await act(async () => {
      await flushMicrotasks();
    });
    expect(navHook.result.current.historyCoveredUpToId).toBe(50);

    // Advance 100ms (halfway through 200ms debounce), then navigate to chan-b!
    await act(async () => {
      vi.advanceTimersByTime(100);
    });
    navHook.rerender({ channelId: "chan-b", status: "live" });

    await act(async () => {
      vi.advanceTimersByTime(500);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([]);
    navHook.unmount();

    // Case B: Interrupted by disconnect before 200ms debounce fires.
    const discHook = renderHook(
      (props: { status: ConnectionStatus }) =>
        useChannelHistory({
          channelId: "chan-a",
          connectionStatus: props.status,
          openSeq: 1,
          subscribeMessages: bus.subscribe,
        }),
      {
        initialProps: { status: "live" as ConnectionStatus },
      },
    );

    await act(async () => {
      await flushMicrotasks();
    });

    await act(async () => {
      vi.advanceTimersByTime(100);
    });
    discHook.rerender({ status: "reconnecting" });

    await act(async () => {
      vi.advanceTimersByTime(500);
      await flushMicrotasks();
    });
    expect(ackCalls).toEqual([]);
    discHook.unmount();
  });

  it("serializes ack requests so overlapping out-of-order acks cannot regress the server cursor (#288)", async () => {
    const bus = createMessageBus();
    let maxMsgId = 10;
    let inFlightAckCount = 0;
    let maxConcurrentAcks = 0;
    const ackPayloads: number[] = [];
    let resolveFirstAck: ((res: Response) => void) | null = null;

    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        if (method === "GET" && url.includes("/messages")) {
          const parsed = new URL(url, "http://localhost");
          const since = Number(parsed.searchParams.get("since") ?? "0");
          const list = since < maxMsgId ? [makeMsg(maxMsgId)] : [];
          return jsonResponse({
            channel: makeChannel("general"),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: list,
          });
        }
        if (method === "POST" && url.includes("/ack")) {
          const body = JSON.parse(String(init?.body)) as {
            last_message_id: number;
          };
          ackPayloads.push(body.last_message_id);
          inFlightAckCount += 1;
          maxConcurrentAcks = Math.max(maxConcurrentAcks, inFlightAckCount);

          if (body.last_message_id === 10) {
            return await new Promise<Response>((resolve) => {
              resolveFirstAck = (res) => {
                inFlightAckCount -= 1;
                resolve(res);
              };
            });
          }
          inFlightAckCount -= 1;
          return jsonResponse({
            channel_id: "general",
            actor: "user",
            last_read_message_id: body.last_message_id,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    renderHook(() =>
      useChannelHistory({
        channelId: "general",
        connectionStatus: "live",
        openSeq: 1,
        subscribeMessages: bus.subscribe,
      }),
    );

    // Hydrate ID 10 and trigger first ack (held in flight).
    await act(async () => {
      await flushMicrotasks();
      vi.advanceTimersByTime(250);
      await flushMicrotasks();
    });
    expect(ackPayloads).toEqual([10]);
    expect(inFlightAckCount).toBe(1);

    // While ack(10) is still in flight, message 11 arrives and REST catch-up covers 11.
    maxMsgId = 11;
    await act(async () => {
      bus.emit(makeMsg(11));
      vi.advanceTimersByTime(400);
      await flushMicrotasks();
    });

    // Second ack MUST NOT overlap the in-flight first ack!
    expect(ackPayloads).toEqual([10]);
    expect(maxConcurrentAcks).toBe(1);

    // Now finish ack(10) -> serialized follow-up ack(11) fires cleanly after debounce.
    await act(async () => {
      resolveFirstAck!(
        jsonResponse({
          channel_id: "general",
          actor: "user",
          last_read_message_id: 10,
          unread_count: 1,
        }),
      );
      await vi.advanceTimersByTimeAsync(0);
      await flushMicrotasks(12);
      await vi.advanceTimersByTimeAsync(250);
      await flushMicrotasks(12);
    });

    expect(ackPayloads).toEqual([10, 11]);
    expect(maxConcurrentAcks).toBe(1);
  });

  it("refreshes channel metadata and pinned_summary on coalesced board_update channels events without re-acking unchanged watermark", async () => {
    const msgBus = createMessageBus();
    const boardBus = createBoardBus();
    let pinned: string | null = "Pin v1";
    const getSinceCalls: number[] = [];
    const ackPayloads: number[] = [];

    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        if (method === "GET" && url.includes("/messages")) {
          const parsed = new URL(url, "http://localhost");
          const since = Number(parsed.searchParams.get("since") ?? "0");
          getSinceCalls.push(since);
          return jsonResponse({
            channel: { ...makeChannel("general"), pinned_summary: pinned },
            pinned_summary: pinned,
            last_read_message_id: 0,
            messages: since === 0 ? [makeMsg(10)] : [],
          });
        }
        if (method === "POST" && url.includes("/ack")) {
          const body = JSON.parse(String(init?.body)) as {
            last_message_id: number;
          };
          ackPayloads.push(body.last_message_id);
          return jsonResponse({
            channel_id: "general",
            actor: "user",
            last_read_message_id: body.last_message_id,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result } = renderHook(() =>
      useChannelHistory({
        channelId: "general",
        connectionStatus: "live",
        openSeq: 1,
        subscribeMessages: msgBus.subscribe,
        subscribeBoardUpdates: boardBus.subscribe,
      }),
    );

    await act(async () => {
      await flushMicrotasks();
      vi.advanceTimersByTime(250);
      await flushMicrotasks();
    });
    expect(result.current.pinnedSummary).toBe("Pin v1");
    expect(getSinceCalls).toEqual([0]);
    expect(ackPayloads).toEqual([10]);

    // Rapid duplicate channels updates coalesce into a single gap-safe GET from since=10.
    pinned = "Pin v2";
    await act(async () => {
      boardBus.emit({ ts: "2026-01-01T00:00:01Z", reasons: ["channels"] });
      boardBus.emit({ ts: "2026-01-01T00:00:01Z", reasons: ["channels"] });
      vi.advanceTimersByTime(350);
      await flushMicrotasks();
    });
    expect(result.current.pinnedSummary).toBe("Pin v2");
    expect(getSinceCalls).toEqual([0, 10]);
    expect(ackPayloads).toEqual([10]);

    // Clearing pinned_summary to null updates state to null cleanly.
    pinned = null;
    await act(async () => {
      boardBus.emit({ ts: "2026-01-01T00:00:02Z", reasons: ["channels"] });
      vi.advanceTimersByTime(150);
      await flushMicrotasks();
    });
    expect(result.current.pinnedSummary).toBeNull();
    expect(getSinceCalls).toEqual([0, 10, 10]);
  });
});
