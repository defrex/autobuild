import { useEffect, useMemo, useRef, useState } from "react";
import {
  Hash,
  PanelRightClose,
  PanelRightOpen,
  Pin,
  Radio,
  RefreshCw,
} from "lucide-react";
import type { ConnectionStatus, Message, TurnRun } from "../api/types";
import type {
  BoardUpdateListener,
  MessageListener,
  TurnUpdateListener,
} from "../hooks/useBoardSync";
import { useChannelHistory } from "../hooks/useChannelHistory";
import { formatElapsedSince, shortActorLabel } from "../utils/format";
import { buildSlugFromChannelId } from "../utils/routing";
import { BuildDetailPanel } from "./BuildDetailPanel";
import { Composer } from "./Composer";
import { MessageItem } from "./MessageItem";

export interface ChannelViewProps {
  channelId: string;
  initialOpenBuildPanel: boolean;
  connectionStatus: ConnectionStatus;
  openSeq: number;
  activeRuns: TurnRun[];
  nowMs: number;
  subscribeMessages: (listener: MessageListener) => () => void;
  subscribeTurnUpdates: (listener: TurnUpdateListener) => () => void;
  subscribeBoardUpdates: (listener: BoardUpdateListener) => () => void;
  onAcked: (
    channelId: string,
    lastReadMessageId: number,
    unreadCount: number,
  ) => void;
  onOpenReceipt: (receiptId: string) => void;
  onOpenTurn: (turnId: string) => void;
}

export function ChannelView({
  channelId,
  initialOpenBuildPanel,
  connectionStatus,
  openSeq,
  activeRuns,
  nowMs,
  subscribeMessages,
  subscribeTurnUpdates,
  subscribeBoardUpdates,
  onAcked,
  onOpenReceipt,
  onOpenTurn,
}: ChannelViewProps) {
  const buildSlug = buildSlugFromChannelId(channelId);
  const [buildPanelOpen, setBuildPanelOpen] = useState(
    Boolean(buildSlug) && initialOpenBuildPanel,
  );

  useEffect(() => {
    setBuildPanelOpen(Boolean(buildSlug) && initialOpenBuildPanel);
  }, [channelId, buildSlug, initialOpenBuildPanel]);

  const {
    pinnedSummary,
    messages,
    initialLastReadId,
    loading,
    hydrated,
    resyncPending,
    error,
    sendMessage,
    retrySync,
  } = useChannelHistory({
    channelId,
    connectionStatus,
    openSeq,
    subscribeMessages,
    subscribeBoardUpdates,
    onAcked,
  });

  const timelineRef = useRef<HTMLDivElement | null>(null);
  const nearBottomRef = useRef(true);
  const prevChannelRef = useRef(channelId);
  const prevCountRef = useRef(0);

  const handleScroll = () => {
    const el = timelineRef.current;
    if (!el) {
      return;
    }
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    nearBottomRef.current = distance < 80;
  };

  useEffect(() => {
    const el = timelineRef.current;
    if (!el) {
      return;
    }
    const channelChanged = prevChannelRef.current !== channelId;
    const countIncreased = messages.length > prevCountRef.current;
    prevChannelRef.current = channelId;
    prevCountRef.current = messages.length;

    if (channelChanged || (countIncreased && nearBottomRef.current)) {
      el.scrollTop = el.scrollHeight;
    }
  }, [channelId, messages.length]);

  // Group top-level messages and thread replies while tolerating orphaned replies.
  const { topLevel, repliesByParent } = useMemo(() => {
    const byId = new Set<number>(messages.map((m) => m.id));
    const replyMap = new Map<number, Message[]>();
    const roots: Message[] = [];

    for (const msg of messages) {
      if (msg.thread_id !== null && byId.has(msg.thread_id)) {
        const list = replyMap.get(msg.thread_id) ?? [];
        list.push(msg);
        replyMap.set(msg.thread_id, list);
      } else {
        roots.push(msg);
      }
    }
    return { topLevel: roots, repliesByParent: replyMap };
  }, [messages]);

  // Identify the first unread top-level message (authored by someone other than `user`)
  // anchored to the initial `last_read_message_id` when entering the channel.
  const firstUnreadRootId = useMemo(() => {
    if (initialLastReadId === null) {
      return null;
    }
    for (const msg of topLevel) {
      if (msg.id > initialLastReadId && msg.author !== "user") {
        return msg.id;
      }
    }
    return null;
  }, [topLevel, initialLastReadId]);

  const handlePost = async (body: string) => {
    await sendMessage(body, undefined, channelId);
  };

  const handleReply = async (threadId: number, body: string) => {
    await sendMessage(body, threadId, channelId);
  };

  return (
    <div className="channel-shell">
      <div className="channel-main">
        <header className="channel-header">
          <div className="channel-header__left">
            <Hash size={17} className="channel-header__hash" />
            <h1 className="channel-header__title">{channelId}</h1>
            <span className="pill pill--count">{messages.length} msgs</span>
            {resyncPending && hydrated && (
              <span
                className="channel-header__syncing"
                title="Synchronizing channel history"
              >
                <RefreshCw size={12} className="spin" />
                <span>Syncing</span>
              </span>
            )}
          </div>

          <div className="channel-header__right">
            {buildSlug && (
              <button
                type="button"
                className="btn btn--ghost btn--sm"
                onClick={() => setBuildPanelOpen((v) => !v)}
                aria-expanded={buildPanelOpen}
              >
                {buildPanelOpen ? (
                  <PanelRightClose size={14} />
                ) : (
                  <PanelRightOpen size={14} />
                )}
                <span>Build Details</span>
              </button>
            )}
          </div>
        </header>

        {pinnedSummary && (
          <div className="pinned-banner" data-testid="pinned-summary">
            <Pin size={14} className="pinned-banner__icon" />
            <div className="pinned-banner__text">{pinnedSummary}</div>
          </div>
        )}

        {activeRuns.length > 0 && (
          <div className="live-activity-banner" data-testid="live-activity-banner">
            <div className="live-activity-banner__label">
              <Radio size={14} className="live-agent-pill__icon" />
              <span>Live agent activity:</span>
            </div>
            <div className="live-activity-banner__runs">
              {activeRuns.map((run) => (
                <button
                  key={run.id}
                  type="button"
                  className="live-agent-pill"
                  onClick={() => onOpenTurn(run.id)}
                  data-testid={`channel-live-turn-${run.id}`}
                >
                  <span>{shortActorLabel(run.actor)}</span>
                  <span className="live-agent-pill__sep">·</span>
                  <span className="mono">{run.runner}</span>
                  <span className="live-agent-pill__sep">·</span>
                  <span className="mono">
                    {formatElapsedSince(run.started_at, nowMs)}
                  </span>
                </button>
              ))}
            </div>
          </div>
        )}

        {error && (
          <div className="error-banner error-banner--inline" role="alert">
            <span>{error}</span>
            <button
              type="button"
              className="btn btn--ghost btn--xs"
              onClick={retrySync}
            >
              Retry
            </button>
          </div>
        )}

        <div
          ref={timelineRef}
          className="channel-timeline"
          onScroll={handleScroll}
          data-testid="channel-timeline"
        >
          {loading && messages.length === 0 ? (
            <div className="empty-state">Loading #{channelId}...</div>
          ) : topLevel.length === 0 ? (
            <div className="empty-state">
              No messages in <span className="mono">#{channelId}</span> yet.
              Post a message below as <strong>user</strong>.
            </div>
          ) : (
            topLevel.map((msg) => (
              <div key={`${channelId}:${msg.id}`}>
                {firstUnreadRootId === msg.id && (
                  <div className="unread-divider" role="separator">
                    <span>New messages</span>
                  </div>
                )}
                <MessageItem
                  message={msg}
                  replies={repliesByParent.get(msg.id) ?? []}
                  onOpenReceipt={onOpenReceipt}
                  onReplySubmit={handleReply}
                />
              </div>
            ))
          )}
        </div>

        <div className="channel-composer-wrap">
          <Composer
            scopeKey={channelId}
            placeholder={`Message #${channelId}... (mention @director or @lead to wake agents)`}
            onSubmit={handlePost}
          />
        </div>
      </div>

      {buildSlug && buildPanelOpen && (
        <BuildDetailPanel
          slug={buildSlug}
          openSeq={openSeq}
          nowMs={nowMs}
          subscribeBoardUpdates={subscribeBoardUpdates}
          subscribeTurnUpdates={subscribeTurnUpdates}
          onClose={() => setBuildPanelOpen(false)}
          onOpenReceipt={onOpenReceipt}
          onOpenTurn={onOpenTurn}
        />
      )}
    </div>
  );
}
