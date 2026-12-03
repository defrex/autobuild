import { useState } from "react";
import {
  FileCheck2,
  GitCommitHorizontal,
  MessageSquare,
  Paperclip,
  Ticket as TicketIcon,
} from "lucide-react";
import type { Attachment, Message } from "../api/types";
import {
  actorRoleBadge,
  formatRelativeTime,
  formatTimestamp,
} from "../utils/format";
import { Composer } from "./Composer";
import { MarkdownBody } from "./MarkdownBody";

export interface MessageItemProps {
  message: Message;
  replies?: Message[];
  isReply?: boolean;
  onOpenReceipt: (receiptId: string) => void;
  onReplySubmit?: (threadId: number, body: string) => Promise<void>;
}

function AttachmentPill({
  attachment,
  onOpenReceipt,
}: {
  attachment: Attachment;
  onOpenReceipt: (receiptId: string) => void;
}) {
  const kind = attachment.kind.toLowerCase();
  if (kind === "receipt") {
    return (
      <button
        type="button"
        className="attachment-pill attachment-pill--receipt"
        onClick={() => onOpenReceipt(attachment.reference)}
        title={`Inspect Verify Receipt ${attachment.reference}`}
      >
        <FileCheck2 size={13} />
        <span className="attachment-pill__kind">receipt</span>
        <span className="mono">{attachment.reference}</span>
      </button>
    );
  }
  if (kind === "commit") {
    return (
      <span className="attachment-pill attachment-pill--commit">
        <GitCommitHorizontal size={13} />
        <span className="attachment-pill__kind">commit</span>
        <span className="mono">{attachment.reference.slice(0, 12)}</span>
      </span>
    );
  }
  if (kind === "ticket") {
    return (
      <span className="attachment-pill attachment-pill--ticket">
        <TicketIcon size={13} />
        <span className="attachment-pill__kind">ticket</span>
        <span className="mono">{attachment.reference}</span>
      </span>
    );
  }
  return (
    <span className="attachment-pill">
      <Paperclip size={13} />
      <span className="attachment-pill__kind">{attachment.kind}</span>
      <span className="mono">{attachment.reference}</span>
    </span>
  );
}

export function MessageItem({
  message,
  replies = [],
  isReply = false,
  onOpenReceipt,
  onReplySubmit,
}: MessageItemProps) {
  const [threadOpen, setThreadOpen] = useState(false);
  const [composerOpen, setComposerOpen] = useState(false);
  const badge = actorRoleBadge(message.author);
  const mentionsUser = message.mentions.includes("user");

  const handleToggleThread = () => {
    setThreadOpen((prev) => !prev);
  };

  const handleOpenReply = () => {
    setThreadOpen(true);
    setComposerOpen(true);
  };

  return (
    <article
      className={[
        "msg-item",
        isReply ? "msg-item--reply" : "",
        mentionsUser ? "msg-item--mention-user" : "",
      ]
        .filter(Boolean)
        .join(" ")}
      data-message-id={message.id}
    >
      <div className="msg-item__header">
        <span className={`actor-badge actor-badge--${badge.tone}`}>
          {badge.label}
        </span>
        <span className="msg-item__id mono">#{message.id}</span>
        <time
          className="msg-item__time"
          dateTime={message.created_at}
          title={message.created_at}
        >
          {formatRelativeTime(message.created_at)} ·{" "}
          {formatTimestamp(message.created_at)}
        </time>
        {!isReply && onReplySubmit && (
          <button
            type="button"
            className="msg-item__reply-btn"
            onClick={handleOpenReply}
          >
            <MessageSquare size={12} />
            <span>Reply</span>
          </button>
        )}
      </div>

      <div className="msg-item__body">
        <MarkdownBody content={message.body} />
      </div>

      {message.attachments.length > 0 && (
        <div className="msg-item__attachments">
          {message.attachments.map((att, idx) => (
            <AttachmentPill
              key={`${att.kind}-${att.reference}-${idx}`}
              attachment={att}
              onOpenReceipt={onOpenReceipt}
            />
          ))}
        </div>
      )}

      {!isReply && (replies.length > 0 || composerOpen) && (
        <div className="msg-thread">
          {replies.length > 0 && (
            <button
              type="button"
              className="msg-thread__toggle"
              onClick={handleToggleThread}
              aria-expanded={threadOpen}
            >
              <MessageSquare size={13} />
              <span>
                {replies.length}{" "}
                {replies.length === 1 ? "reply" : "replies"}
              </span>
              <span className="msg-thread__toggle-hint">
                {threadOpen ? "Hide thread" : "Show thread"}
              </span>
            </button>
          )}

          {threadOpen && (
            <div className="msg-thread__list">
              {replies.map((reply) => (
                <MessageItem
                  key={reply.id}
                  message={reply}
                  isReply
                  onOpenReceipt={onOpenReceipt}
                />
              ))}

              {onReplySubmit && (
                <div className="msg-thread__composer">
                  <Composer
                    key={`${message.channel_id}:thread:${message.id}`}
                    scopeKey={`${message.channel_id}:thread:${message.id}`}
                    compact
                    autoFocus={composerOpen}
                    placeholder={`Reply in thread #${message.id}...`}
                    submitLabel="Reply"
                    onSubmit={async (body) => {
                      await onReplySubmit(message.id, body);
                    }}
                  />
                </div>
              )}
            </div>
          )}
        </div>
      )}
    </article>
  );
}
