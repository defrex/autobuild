import { describe, expect, it, vi, afterEach } from "vitest";
import {
  ackChannel,
  clampChannelPageSize,
  fetchAllChannelMessages,
  isAbortError,
} from "../api/client";
import type { Channel, Message } from "../api/types";
import { highestMessageId, mergeMessagesById } from "../utils/messages";

function makeChannel(id = "general"): Channel {
  return {
    id,
    kind: "repo",
    build_id: null,
    pinned_summary: null,
    created_at: "2026-01-01T00:00:00Z",
  };
}

function makeMsg(id: number, channelId = "general", body?: string): Message {
  return {
    id,
    channel_id: channelId,
    thread_id: null,
    author: "director",
    body: body ?? `Message ${id}`,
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

describe("clampChannelPageSize", () => {
  it("clamps values into [1, 1000] and defaults undefined/non-finite to 1000", () => {
    expect(clampChannelPageSize(undefined)).toBe(1000);
    expect(clampChannelPageSize(Number.NaN)).toBe(1000);
    expect(clampChannelPageSize(Number.POSITIVE_INFINITY)).toBe(1000);
    expect(clampChannelPageSize(5000)).toBe(1000);
    expect(clampChannelPageSize(1001)).toBe(1000);
    expect(clampChannelPageSize(1000)).toBe(1000);
    expect(clampChannelPageSize(250.9)).toBe(250);
    expect(clampChannelPageSize(1)).toBe(1);
    expect(clampChannelPageSize(0)).toBe(1);
    expect(clampChannelPageSize(-50)).toBe(1);
  });
});

describe("fetchAllChannelMessages", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("clamps pageSize > 1000 to limit=1000 and continues past a full 1000-row first page", async () => {
    const requestedUrls: string[] = [];
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      requestedUrls.push(url);
      const parsed = new URL(url, "http://localhost");
      const since = Number(parsed.searchParams.get("since") ?? "0");
      const limit = Number(parsed.searchParams.get("limit") ?? "200");
      expect(limit).toBe(1000);

      if (since === 0) {
        const page1 = Array.from({ length: 1000 }, (_, i) => makeMsg(i + 1));
        return jsonResponse({
          channel: makeChannel(),
          pinned_summary: null,
          last_read_message_id: 0,
          messages: page1,
        });
      }
      expect(since).toBe(1000);
      return jsonResponse({
        channel: makeChannel(),
        pinned_summary: null,
        last_read_message_id: 0,
        messages: [makeMsg(1001), makeMsg(1002)],
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const result = await fetchAllChannelMessages("general", { pageSize: 5000 });
    expect(requestedUrls).toHaveLength(2);
    expect(result.messages).toHaveLength(1002);
    expect(result.coveredUpToId).toBe(1002);
  });

  it("paginates past 10 pages (12 full pages + tail) to complete exhaustion with no page cap", async () => {
    const totalMessages = 25; // 12 pages of size 2 + 1 final page of size 1 = 13 pages
    const allMsgs = Array.from({ length: totalMessages }, (_, i) =>
      makeMsg(i + 1),
    );
    const seenWatermarks: number[] = [];

    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const parsed = new URL(String(input), "http://localhost");
      const since = Number(parsed.searchParams.get("since") ?? "0");
      const limit = Number(parsed.searchParams.get("limit") ?? "200");
      const slice = allMsgs.filter((m) => m.id > since).slice(0, limit);
      return jsonResponse({
        channel: makeChannel(),
        pinned_summary: "Rolling summary",
        last_read_message_id: 5,
        messages: slice,
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const result = await fetchAllChannelMessages("general", {
      pageSize: 2,
      onPage: (_page, meta) => {
        seenWatermarks.push(meta.coveredUpToId);
      },
    });

    expect(fetchMock).toHaveBeenCalledTimes(13);
    expect(result.messages).toHaveLength(25);
    expect(result.messages[0].id).toBe(1);
    expect(result.messages[24].id).toBe(25);
    expect(result.coveredUpToId).toBe(25);
    expect(result.pinned_summary).toBe("Rolling summary");
    expect(result.last_read_message_id).toBe(5);
    expect(seenWatermarks[seenWatermarks.length - 1]).toBe(25);
  });

  it("stops safely if server returns non-monotonic IDs", async () => {
    const fetchMock = vi.fn(async () =>
      jsonResponse({
        channel: makeChannel(),
        pinned_summary: null,
        last_read_message_id: 0,
        messages: [makeMsg(10), makeMsg(5)],
      }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const result = await fetchAllChannelMessages("general", {
      since: 10,
      pageSize: 2,
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(result.coveredUpToId).toBe(10);
  });

  it("supports AbortSignal cancellation mid-pagination", async () => {
    const controller = new AbortController();
    let callCount = 0;

    const fetchMock = vi.fn(async () => {
      callCount += 1;
      if (callCount === 2) {
        controller.abort();
      }
      return jsonResponse({
        channel: makeChannel(),
        pinned_summary: null,
        last_read_message_id: 0,
        messages: [makeMsg(callCount * 2 - 1), makeMsg(callCount * 2)],
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    await expect(
      fetchAllChannelMessages("general", {
        pageSize: 2,
        signal: controller.signal,
      }),
    ).rejects.toSatisfy((err: unknown) => isAbortError(err));
    expect(callCount).toBe(2);
  });
});

describe("mergeMessagesById and ackChannel", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("deduplicates by id, updates existing entries, and returns sorted ascending", () => {
    const existing = [makeMsg(1, "general", "v1"), makeMsg(3)];
    const incoming = [makeMsg(2), makeMsg(1, "general", "v2"), makeMsg(4)];
    const merged = mergeMessagesById(existing, incoming);
    expect(merged.map((m) => m.id)).toEqual([1, 2, 3, 4]);
    expect(merged[0].body).toBe("v2");
    expect(highestMessageId(merged)).toBe(4);
  });

  it("always sends explicit last_message_id JSON payload and rejects invalid IDs", async () => {
    const fetchMock = vi.fn(async (_url: RequestInfo | URL, init?: RequestInit) => {
      expect(init?.method).toBe("POST");
      expect(JSON.parse(String(init?.body))).toEqual({ last_message_id: 42 });
      return jsonResponse({
        channel_id: "general",
        actor: "user",
        last_read_message_id: 42,
        unread_count: 0,
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const res = await ackChannel("general", 42);
    expect(res.last_read_message_id).toBe(42);
    expect(() => ackChannel("general", -1)).toThrow(RangeError);
    expect(() => ackChannel("general", 1.5)).toThrow(RangeError);
  });
});
