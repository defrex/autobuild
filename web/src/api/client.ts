import type {
  AckResponse,
  BuildDetailResponse,
  Channel,
  ChannelMessagesResponse,
  Message,
  OverviewResponse,
  ReceiptDetailResponse,
  RunDetailResponse,
} from "./types";

export const MAX_CHANNEL_PAGE_SIZE = 1000;
export const MIN_CHANNEL_PAGE_SIZE = 1;

export class ApiRequestError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiRequestError";
    this.status = status;
  }
}

export function isAbortError(err: unknown): boolean {
  if (!err || typeof err !== "object") {
    return false;
  }
  const name = (err as { name?: unknown }).name;
  return name === "AbortError";
}

function createAbortError(): Error {
  if (typeof DOMException !== "undefined") {
    return new DOMException("The operation was aborted.", "AbortError");
  }
  const err = new Error("The operation was aborted.");
  err.name = "AbortError";
  return err;
}

export function clampChannelPageSize(pageSize?: number): number {
  if (pageSize === undefined || !Number.isFinite(pageSize)) {
    return MAX_CHANNEL_PAGE_SIZE;
  }
  const floored = Math.floor(pageSize);
  if (floored < MIN_CHANNEL_PAGE_SIZE) {
    return MIN_CHANNEL_PAGE_SIZE;
  }
  if (floored > MAX_CHANNEL_PAGE_SIZE) {
    return MAX_CHANNEL_PAGE_SIZE;
  }
  return floored;
}

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: {
      Accept: "application/json",
      ...(init?.headers ?? {}),
    },
  });

  if (!res.ok) {
    let message = `HTTP ${res.status}`;
    try {
      const data = (await res.json()) as { error?: unknown };
      if (typeof data?.error === "string" && data.error.trim().length > 0) {
        message = data.error;
      }
    } catch {
      try {
        const text = await res.text();
        if (text.trim().length > 0) {
          message = text.trim();
        }
      } catch {
        // Keep HTTP status fallback.
      }
    }
    throw new ApiRequestError(res.status, message);
  }

  return (await res.json()) as T;
}

export function fetchOverview(signal?: AbortSignal): Promise<OverviewResponse> {
  return requestJson<OverviewResponse>("/api/overview", { signal });
}

export function fetchBuildDetail(
  slug: string,
  signal?: AbortSignal,
): Promise<BuildDetailResponse> {
  return requestJson<BuildDetailResponse>(
    `/api/builds/${encodeURIComponent(slug)}`,
    { signal },
  );
}

export interface FetchChannelMessagesOptions {
  since?: number;
  limit?: number;
  thread?: number;
  signal?: AbortSignal;
}

export function fetchChannelMessages(
  channelId: string,
  opts?: FetchChannelMessagesOptions,
): Promise<ChannelMessagesResponse> {
  const params = new URLSearchParams();
  if (opts?.since !== undefined) {
    params.set("since", String(opts.since));
  }
  if (opts?.limit !== undefined) {
    params.set("limit", String(clampChannelPageSize(opts.limit)));
  }
  if (opts?.thread !== undefined) {
    params.set("thread", String(opts.thread));
  }
  const query = params.toString();
  const path = `/api/channels/${encodeURIComponent(channelId)}/messages${query ? `?${query}` : ""}`;
  return requestJson<ChannelMessagesResponse>(path, { signal: opts?.signal });
}

export interface ChannelPageMeta {
  channel: Channel;
  pinned_summary: string | null;
  last_read_message_id: number;
  coveredUpToId: number;
}

export interface FetchAllChannelMessagesOptions {
  since?: number;
  pageSize?: number;
  signal?: AbortSignal;
  onPage?: (page: Message[], meta: ChannelPageMeta) => void;
}

export interface FetchAllChannelMessagesResult {
  channel: Channel;
  pinned_summary: string | null;
  last_read_message_id: number;
  messages: Message[];
  coveredUpToId: number;
}

/**
 * Paginates oldest-first (`id > since`) through the entire channel history to
 * exhaustion without an arbitrary page cap.
 *
 * Clamps `pageSize` into `[1, 1000]` before both the request `limit` parameter
 * and the short-page exhaustion check (`page.length < effectivePageSize`) so
 * callers passing `> 1000` can never falsely terminate after the server's
 * 1000-row cap.
 */
export async function fetchAllChannelMessages(
  channelId: string,
  opts?: FetchAllChannelMessagesOptions,
): Promise<FetchAllChannelMessagesResult> {
  const effectivePageSize = clampChannelPageSize(opts?.pageSize);
  let cursor =
    opts?.since !== undefined && Number.isFinite(opts.since) && opts.since >= 0
      ? Math.floor(opts.since)
      : 0;

  let latestMeta: {
    channel: Channel;
    pinned_summary: string | null;
    last_read_message_id: number;
  } | null = null;
  const allMessages: Message[] = [];

  for (;;) {
    if (opts?.signal?.aborted) {
      throw createAbortError();
    }

    const res = await fetchChannelMessages(channelId, {
      since: cursor,
      limit: effectivePageSize,
      signal: opts?.signal,
    });

    if (opts?.signal?.aborted) {
      throw createAbortError();
    }

    latestMeta = {
      channel: res.channel,
      pinned_summary: res.pinned_summary,
      last_read_message_id:
        latestMeta !== null
          ? latestMeta.last_read_message_id
          : res.last_read_message_id,
    };

    const page = res.messages;
    if (page.length === 0) {
      opts?.onPage?.(page, {
        ...latestMeta,
        coveredUpToId: cursor,
      });
      break;
    }

    const lastMsg = page[page.length - 1];
    const lastId = lastMsg.id;

    allMessages.push(...page);

    if (lastId <= cursor) {
      // Defensive guard against malformed non-monotonic server responses.
      opts?.onPage?.(page, {
        ...latestMeta,
        coveredUpToId: cursor,
      });
      break;
    }

    cursor = lastId;
    opts?.onPage?.(page, {
      ...latestMeta,
      coveredUpToId: cursor,
    });

    if (page.length < effectivePageSize) {
      break;
    }
  }

  return {
    channel: latestMeta!.channel,
    pinned_summary: latestMeta!.pinned_summary,
    last_read_message_id: latestMeta!.last_read_message_id,
    messages: allMessages,
    coveredUpToId: cursor,
  };
}

export function postChannelMessage(
  channelId: string,
  body: string,
  threadId?: number,
): Promise<Message> {
  const payload: { body: string; thread_id?: number } = { body };
  if (threadId !== undefined) {
    payload.thread_id = threadId;
  }
  return requestJson<Message>(
    `/api/channels/${encodeURIComponent(channelId)}/messages`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    },
  );
}

/**
 * Advances `user`'s read cursor on `channelId` to an explicit `lastMessageId`.
 * Always sends `{ last_message_id }` and never sends an empty `{}` ack.
 */
export function ackChannel(
  channelId: string,
  lastMessageId: number,
  signal?: AbortSignal,
): Promise<AckResponse> {
  if (!Number.isInteger(lastMessageId) || lastMessageId < 0) {
    throw new RangeError(
      `ackChannel requires a non-negative integer lastMessageId, got ${lastMessageId}`,
    );
  }
  return requestJson<AckResponse>(
    `/api/channels/${encodeURIComponent(channelId)}/ack`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ last_message_id: lastMessageId }),
      signal,
    },
  );
}

export function fetchRunDetail(
  turnId: string,
  raw = false,
  signal?: AbortSignal,
): Promise<RunDetailResponse> {
  const query = raw ? "?raw=true" : "";
  return requestJson<RunDetailResponse>(
    `/api/runs/${encodeURIComponent(turnId)}${query}`,
    { signal },
  );
}

export function fetchReceiptDetail(
  receiptId: string,
  signal?: AbortSignal,
): Promise<ReceiptDetailResponse> {
  return requestJson<ReceiptDetailResponse>(
    `/api/receipts/${encodeURIComponent(receiptId)}`,
    { signal },
  );
}
