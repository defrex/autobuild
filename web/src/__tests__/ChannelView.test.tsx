import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BoardUpdateEvent,
  Channel,
  ConnectionStatus,
  Message,
} from "../api/types";
import { ChannelView } from "../components/ChannelView";
import type {
  BoardUpdateListener,
  MessageListener,
  TurnUpdateListener,
} from "../hooks/useBoardSync";

function makeChannel(id: string, pinnedSummary: string | null = null): Channel {
  return {
    id,
    kind: id.startsWith("build-") ? "build" : "repo",
    build_id: null,
    pinned_summary: pinnedSummary,
    created_at: "2026-01-01T00:00:00Z",
  };
}

function makeMsg(
  id: number,
  channelId: string,
  body = `Message #${id}`,
  author = "lead:alpha",
): Message {
  return {
    id,
    channel_id: channelId,
    thread_id: null,
    author,
    body,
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

function createBuses() {
  const messageListeners = new Set<MessageListener>();
  const turnListeners = new Set<TurnUpdateListener>();
  const boardListeners = new Set<BoardUpdateListener>();
  return {
    subscribeMessages: (fn: MessageListener) => {
      messageListeners.add(fn);
      return () => messageListeners.delete(fn);
    },
    subscribeTurnUpdates: (fn: TurnUpdateListener) => {
      turnListeners.add(fn);
      return () => turnListeners.delete(fn);
    },
    subscribeBoardUpdates: (fn: BoardUpdateListener) => {
      boardListeners.add(fn);
      return () => boardListeners.delete(fn);
    },
    emitBoardUpdate: (ev: BoardUpdateEvent) => {
      for (const fn of boardListeners) {
        fn(ev);
      }
    },
  };
}

async function flushMicrotasks(rounds = 8) {
  for (let i = 0; i < rounds; i += 1) {
    await Promise.resolve();
  }
}

describe("ChannelView composer isolation and live channel metadata updates", () => {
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

  it("isolates unsent drafts across channel navigation so Ctrl+Enter never posts to the wrong channel", async () => {
    const buses = createBuses();
    const postCalls: Array<{ channelId: string; body: string }> = [];

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        const match = url.match(/\/api\/channels\/([^/]+)\/(messages|ack)/);
        const channelId = match ? decodeURIComponent(match[1]) : "unknown";
        const endpoint = match?.[2];

        if (method === "GET" && endpoint === "messages") {
          return jsonResponse({
            channel: makeChannel(channelId),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: [],
          });
        }
        if (method === "POST" && endpoint === "messages") {
          const parsed = JSON.parse(String(init?.body)) as { body: string };
          postCalls.push({ channelId, body: parsed.body });
          return jsonResponse(makeMsg(10, channelId, parsed.body, "user"), 201);
        }
        if (method === "POST" && endpoint === "ack") {
          return jsonResponse({
            channel_id: channelId,
            actor: "user",
            last_read_message_id: 0,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    const renderChannel = (channelId: string) => (
      <ChannelView
        channelId={channelId}
        initialOpenBuildPanel={false}
        connectionStatus={"live" as ConnectionStatus}
        openSeq={1}
        activeRuns={[]}
        nowMs={Date.now()}
        subscribeMessages={buses.subscribeMessages}
        subscribeTurnUpdates={buses.subscribeTurnUpdates}
        subscribeBoardUpdates={buses.subscribeBoardUpdates}
        onAcked={() => {}}
        onOpenReceipt={() => {}}
        onOpenTurn={() => {}}
      />
    );

    const { rerender } = render(renderChannel("build-alpha"));
    await act(async () => {
      await flushMicrotasks();
    });

    const alphaInput = screen.getByPlaceholderText(
      /Message #build-alpha\.\.\./,
    ) as HTMLTextAreaElement;
    fireEvent.change(alphaInput, {
      target: { value: "@lead merge alpha now" },
    });
    expect(alphaInput.value).toBe("@lead merge alpha now");

    // Navigate to #build-beta: draft must NOT leak and Ctrl+Enter must NOT send!
    rerender(renderChannel("build-beta"));
    await act(async () => {
      await flushMicrotasks();
    });

    const betaInput = screen.getByPlaceholderText(
      /Message #build-beta\.\.\./,
    ) as HTMLTextAreaElement;
    expect(betaInput.value).toBe("");

    await act(async () => {
      fireEvent.keyDown(betaInput, { key: "Enter", ctrlKey: true });
      await flushMicrotasks();
    });
    expect(postCalls).toEqual([]);

    // Navigating back to #build-alpha restores its own isolated draft.
    rerender(renderChannel("build-alpha"));
    await act(async () => {
      await flushMicrotasks();
    });
    const alphaInputAgain = screen.getByPlaceholderText(
      /Message #build-alpha\.\.\./,
    ) as HTMLTextAreaElement;
    expect(alphaInputAgain.value).toBe("@lead merge alpha now");
  });

  it("scopes in-flight send resolution and failure strictly to the originating channel without clobbering the new channel", async () => {
    const buses = createBuses();
    let resolveAlphaSend: ((res: Response) => void) | null = null;
    let rejectGammaSend: ((err: Error) => void) | null = null;
    const postCalls: Array<{ channelId: string; body: string }> = [];

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        const match = url.match(/\/api\/channels\/([^/]+)\/(messages|ack)/);
        const channelId = match ? decodeURIComponent(match[1]) : "unknown";
        const endpoint = match?.[2];

        if (method === "GET" && endpoint === "messages") {
          return jsonResponse({
            channel: makeChannel(channelId),
            pinned_summary: null,
            last_read_message_id: 0,
            messages: [],
          });
        }
        if (method === "POST" && endpoint === "messages") {
          const parsed = JSON.parse(String(init?.body)) as { body: string };
          postCalls.push({ channelId, body: parsed.body });
          if (channelId === "build-alpha") {
            return await new Promise<Response>((resolve) => {
              resolveAlphaSend = resolve;
            });
          }
          if (channelId === "build-gamma") {
            return await new Promise<Response>((_resolve, reject) => {
              rejectGammaSend = reject;
            });
          }
          return jsonResponse(makeMsg(99, channelId, parsed.body, "user"), 201);
        }
        if (method === "POST" && endpoint === "ack") {
          return jsonResponse({
            channel_id: channelId,
            actor: "user",
            last_read_message_id: 0,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    const renderChannel = (channelId: string) => (
      <ChannelView
        channelId={channelId}
        initialOpenBuildPanel={false}
        connectionStatus={"live" as ConnectionStatus}
        openSeq={1}
        activeRuns={[]}
        nowMs={Date.now()}
        subscribeMessages={buses.subscribeMessages}
        subscribeTurnUpdates={buses.subscribeTurnUpdates}
        subscribeBoardUpdates={buses.subscribeBoardUpdates}
        onAcked={() => {}}
        onOpenReceipt={() => {}}
        onOpenTurn={() => {}}
      />
    );

    const { rerender } = render(renderChannel("build-alpha"));
    await act(async () => {
      await flushMicrotasks();
    });

    // Start an in-flight send in #build-alpha.
    const alphaInput = screen.getByPlaceholderText(
      /Message #build-alpha\.\.\./,
    ) as HTMLTextAreaElement;
    fireEvent.change(alphaInput, { target: { value: "ship alpha" } });
    fireEvent.click(screen.getByRole("button", { name: /Send/i }));
    expect(postCalls).toEqual([{ channelId: "build-alpha", body: "ship alpha" }]);
    expect(alphaInput.disabled).toBe(true);

    // Navigate to #build-beta while alpha's send is still pending, and type a new draft.
    rerender(renderChannel("build-beta"));
    await act(async () => {
      await flushMicrotasks();
    });

    const betaInput = screen.getByPlaceholderText(
      /Message #build-beta\.\.\./,
    ) as HTMLTextAreaElement;
    expect(betaInput.disabled).toBe(false);
    expect(betaInput.value).toBe("");
    fireEvent.change(betaInput, { target: { value: "keep beta draft" } });
    expect(betaInput.value).toBe("keep beta draft");

    // Resolve alpha's in-flight send: beta's draft MUST stay intact and enabled!
    await act(async () => {
      resolveAlphaSend!(
        jsonResponse(makeMsg(11, "build-alpha", "ship alpha", "user"), 201),
      );
      await flushMicrotasks();
    });

    expect(betaInput.value).toBe("keep beta draft");
    expect(betaInput.disabled).toBe(false);

    // Returning to #build-alpha shows its composer cleared after successful completion.
    rerender(renderChannel("build-alpha"));
    await act(async () => {
      await flushMicrotasks();
    });
    const alphaInputAfter = screen.getByPlaceholderText(
      /Message #build-alpha\.\.\./,
    ) as HTMLTextAreaElement;
    expect(alphaInputAfter.value).toBe("");
    expect(alphaInputAfter.disabled).toBe(false);

    // Also verify an in-flight send failure on #build-gamma never leaks an error into #build-beta.
    rerender(renderChannel("build-gamma"));
    await act(async () => {
      await flushMicrotasks();
    });
    const gammaInput = screen.getByPlaceholderText(
      /Message #build-gamma\.\.\./,
    ) as HTMLTextAreaElement;
    fireEvent.change(gammaInput, { target: { value: "gamma retryable" } });
    fireEvent.click(screen.getByRole("button", { name: /Send/i }));

    rerender(renderChannel("build-beta"));
    await act(async () => {
      await flushMicrotasks();
    });

    await act(async () => {
      rejectGammaSend!(new Error("server unavailable"));
      await flushMicrotasks();
    });

    // #build-beta still has its own draft and NO error banner from gamma.
    const betaInputStill = screen.getByPlaceholderText(
      /Message #build-beta\.\.\./,
    ) as HTMLTextAreaElement;
    expect(betaInputStill.value).toBe("keep beta draft");
    expect(screen.queryByRole("alert")).toBeNull();

    // Returning to #build-gamma preserves its failed draft + error for retry.
    rerender(renderChannel("build-gamma"));
    await act(async () => {
      await flushMicrotasks();
    });
    const gammaInputAfter = screen.getByPlaceholderText(
      /Message #build-gamma\.\.\./,
    ) as HTMLTextAreaElement;
    expect(gammaInputAfter.value).toBe("gamma retryable");
    expect(screen.getByRole("alert").textContent).toContain("server unavailable");
  });

  it("isolates thread reply composers cleanly across channel switches", async () => {
    const buses = createBuses();
    let resolveAlphaReply: ((res: Response) => void) | null = null;

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        const match = url.match(/\/api\/channels\/([^/]+)\/(messages|ack)/);
        const channelId = match ? decodeURIComponent(match[1]) : "unknown";
        const endpoint = match?.[2];

        if (method === "GET" && endpoint === "messages") {
          return jsonResponse({
            channel: makeChannel(channelId),
            pinned_summary: null,
            last_read_message_id: 0,
            // Deliberately use the same numeric message id across channels to
            // verify MessageItem/thread Composer are keyed by channel as well.
            messages: [makeMsg(1, channelId, `Root in ${channelId}`)],
          });
        }
        if (method === "POST" && endpoint === "messages") {
          return await new Promise<Response>((resolve) => {
            resolveAlphaReply = resolve;
          });
        }
        if (method === "POST" && endpoint === "ack") {
          return jsonResponse({
            channel_id: channelId,
            actor: "user",
            last_read_message_id: 1,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    const renderChannel = (channelId: string) => (
      <ChannelView
        channelId={channelId}
        initialOpenBuildPanel={false}
        connectionStatus={"live" as ConnectionStatus}
        openSeq={1}
        activeRuns={[]}
        nowMs={Date.now()}
        subscribeMessages={buses.subscribeMessages}
        subscribeTurnUpdates={buses.subscribeTurnUpdates}
        subscribeBoardUpdates={buses.subscribeBoardUpdates}
        onAcked={() => {}}
        onOpenReceipt={() => {}}
        onOpenTurn={() => {}}
      />
    );

    const { rerender } = render(renderChannel("build-alpha"));
    await act(async () => {
      await flushMicrotasks();
    });

    // Open thread #1 reply composer in #build-alpha and start an in-flight reply.
    fireEvent.click(screen.getByRole("button", { name: /^Reply$/i }));
    const alphaReplyInput = screen.getByPlaceholderText(
      "Reply in thread #1...",
    ) as HTMLTextAreaElement;
    fireEvent.change(alphaReplyInput, { target: { value: "alpha reply" } });
    const replyButtons = screen.getAllByRole("button", { name: /^Reply$/i });
    fireEvent.click(replyButtons[replyButtons.length - 1]);

    // Switch to #build-beta: its thread #1 reply composer must be closed/fresh.
    rerender(renderChannel("build-beta"));
    await act(async () => {
      await flushMicrotasks();
    });

    expect(screen.queryByPlaceholderText("Reply in thread #1...")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /^Reply$/i }));
    const betaReplyInput = screen.getByPlaceholderText(
      "Reply in thread #1...",
    ) as HTMLTextAreaElement;
    expect(betaReplyInput.value).toBe("");
    fireEvent.change(betaReplyInput, { target: { value: "beta reply draft" } });

    // Resolving alpha's in-flight thread reply must NOT touch beta's reply composer.
    await act(async () => {
      resolveAlphaReply!(
        jsonResponse(makeMsg(2, "build-alpha", "alpha reply", "user"), 201),
      );
      await flushMicrotasks();
    });
    expect(betaReplyInput.value).toBe("beta reply draft");
  });

  it("refreshes and clears the open channel pinned_summary banner live on board_update channels events without posting a message", async () => {
    const buses = createBuses();
    let currentPinned: string | null = "Initial pinned summary";
    const getMessagesCalls: string[] = [];

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        const match = url.match(/\/api\/channels\/([^/]+)\/(messages|ack)/);
        const channelId = match ? decodeURIComponent(match[1]) : "unknown";
        const endpoint = match?.[2];

        if (method === "GET" && endpoint === "messages") {
          getMessagesCalls.push(url);
          const parsed = new URL(url, "http://localhost");
          const since = Number(parsed.searchParams.get("since") ?? "0");
          return jsonResponse({
            channel: makeChannel(channelId, currentPinned),
            pinned_summary: currentPinned,
            last_read_message_id: 5,
            messages: since === 0 ? [makeMsg(5, channelId, "Initial msg")] : [],
          });
        }
        if (method === "POST" && endpoint === "ack") {
          return jsonResponse({
            channel_id: channelId,
            actor: "user",
            last_read_message_id: 5,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    render(
      <ChannelView
        channelId="build-alpha"
        initialOpenBuildPanel={false}
        connectionStatus={"live" as ConnectionStatus}
        openSeq={1}
        activeRuns={[]}
        nowMs={Date.now()}
        subscribeMessages={buses.subscribeMessages}
        subscribeTurnUpdates={buses.subscribeTurnUpdates}
        subscribeBoardUpdates={buses.subscribeBoardUpdates}
        onAcked={() => {}}
        onOpenReceipt={() => {}}
        onOpenTurn={() => {}}
      />,
    );

    await act(async () => {
      await flushMicrotasks();
    });

    expect(screen.getByTestId("pinned-summary").textContent).toBe(
      "Initial pinned summary",
    );
    expect(getMessagesCalls).toHaveLength(1);

    // Non-`channels` board_update must NOT trigger a channel history refresh.
    await act(async () => {
      buses.emitBoardUpdate({
        ts: "2026-01-01T00:00:01Z",
        reasons: ["builds", "turns"],
      });
      vi.advanceTimersByTime(300);
      await flushMicrotasks();
    });
    expect(getMessagesCalls).toHaveLength(1);

    // Update pinned_summary on server and emit board_update with reasons=['channels'] (NO new message).
    currentPinned = "Stage: reviewing (vfy_abc123)";
    await act(async () => {
      buses.emitBoardUpdate({
        ts: "2026-01-01T00:00:02Z",
        reasons: ["channels"],
      });
      vi.advanceTimersByTime(150);
      await flushMicrotasks();
    });

    expect(screen.getByTestId("pinned-summary").textContent).toBe(
      "Stage: reviewing (vfy_abc123)",
    );
    expect(getMessagesCalls).toHaveLength(2);
    expect(getMessagesCalls[1]).toContain("since=5");

    // Clear pinned_summary to null and emit board_update with reasons=['channels'] -> banner disappears!
    currentPinned = null;
    await act(async () => {
      buses.emitBoardUpdate({
        ts: "2026-01-01T00:00:03Z",
        reasons: ["channels"],
      });
      vi.advanceTimersByTime(150);
      await flushMicrotasks();
    });

    expect(screen.queryByTestId("pinned-summary")).toBeNull();

    // Set again then clear to empty string "" -> banner also disappears cleanly!
    currentPinned = "Temporarily re-pinned";
    await act(async () => {
      buses.emitBoardUpdate({
        ts: "2026-01-01T00:00:04Z",
        reasons: ["channels"],
      });
      vi.advanceTimersByTime(150);
      await flushMicrotasks();
    });
    expect(screen.getByTestId("pinned-summary").textContent).toBe(
      "Temporarily re-pinned",
    );

    currentPinned = "";
    await act(async () => {
      buses.emitBoardUpdate({
        ts: "2026-01-01T00:00:05Z",
        reasons: ["channels"],
      });
      vi.advanceTimersByTime(150);
      await flushMicrotasks();
    });
    expect(screen.queryByTestId("pinned-summary")).toBeNull();
  });

  it("prevents stale channels board_update responses from clobbering the newly active channel across rapid switches", async () => {
    const buses = createBuses();
    let resolveSlowAlphaRefresh: ((res: Response) => void) | null = null;
    let alphaCalls = 0;

    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = init?.method ?? "GET";
        const match = url.match(/\/api\/channels\/([^/]+)\/(messages|ack)/);
        const channelId = match ? decodeURIComponent(match[1]) : "unknown";
        const endpoint = match?.[2];

        if (method === "GET" && endpoint === "messages") {
          if (channelId === "build-alpha") {
            alphaCalls += 1;
            if (alphaCalls === 2) {
              return await new Promise<Response>((resolve) => {
                resolveSlowAlphaRefresh = resolve;
              });
            }
            return jsonResponse({
              channel: makeChannel("build-alpha", "Alpha pin"),
              pinned_summary: "Alpha pin",
              last_read_message_id: 0,
              messages: [],
            });
          }
          return jsonResponse({
            channel: makeChannel("build-beta", "Beta pin"),
            pinned_summary: "Beta pin",
            last_read_message_id: 0,
            messages: [],
          });
        }
        if (method === "POST" && endpoint === "ack") {
          return jsonResponse({
            channel_id: channelId,
            actor: "user",
            last_read_message_id: 0,
            unread_count: 0,
          });
        }
        throw new Error(`Unexpected fetch: ${method} ${url}`);
      }),
    );

    const renderChannel = (channelId: string) => (
      <ChannelView
        channelId={channelId}
        initialOpenBuildPanel={false}
        connectionStatus={"live" as ConnectionStatus}
        openSeq={1}
        activeRuns={[]}
        nowMs={Date.now()}
        subscribeMessages={buses.subscribeMessages}
        subscribeTurnUpdates={buses.subscribeTurnUpdates}
        subscribeBoardUpdates={buses.subscribeBoardUpdates}
        onAcked={() => {}}
        onOpenReceipt={() => {}}
        onOpenTurn={() => {}}
      />
    );

    const { rerender } = render(renderChannel("build-alpha"));
    await act(async () => {
      await flushMicrotasks();
    });
    expect(screen.getByTestId("pinned-summary").textContent).toBe("Alpha pin");

    // Emit channels board_update on alpha -> triggers slow refresh request #2.
    await act(async () => {
      buses.emitBoardUpdate({
        ts: "2026-01-01T00:00:02Z",
        reasons: ["channels"],
      });
      vi.advanceTimersByTime(150);
      await flushMicrotasks();
    });
    expect(alphaCalls).toBe(2);

    // Rapidly navigate to #build-beta before alpha's refresh resolves.
    rerender(renderChannel("build-beta"));
    await act(async () => {
      await flushMicrotasks();
    });
    expect(screen.getByTestId("pinned-summary").textContent).toBe("Beta pin");

    // Now resolve the stale alpha response: #build-beta's pinned banner MUST stay "Beta pin"!
    await act(async () => {
      resolveSlowAlphaRefresh!(
        jsonResponse({
          channel: makeChannel("build-alpha", "Stale alpha pin"),
          pinned_summary: "Stale alpha pin",
          last_read_message_id: 0,
          messages: [],
        }),
      );
      await flushMicrotasks();
    });
    expect(screen.getByTestId("pinned-summary").textContent).toBe("Beta pin");
  });
});
