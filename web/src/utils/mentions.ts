export interface MentionSegment {
  type: "text" | "mention";
  value: string;
  handle?: string;
  isUser?: boolean;
}

// Matches @handle tokens only when preceded by start-of-string or a non-word /
// non-email-local character (so `foo@bar.com` is NOT treated as a mention).
const MENTION_REGEX = /(^|[^a-zA-Z0-9_.+-])(@([a-zA-Z0-9_:-]+))/g;

export function splitMentions(text: string): MentionSegment[] {
  if (!text.includes("@")) {
    return [{ type: "text", value: text }];
  }

  const segments: MentionSegment[] = [];
  let lastIndex = 0;

  MENTION_REGEX.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = MENTION_REGEX.exec(text)) !== null) {
    const prefix = match[1];
    const fullMention = match[2];
    const handle = match[3];
    const mentionStart = match.index + prefix.length;

    if (mentionStart > lastIndex) {
      segments.push({
        type: "text",
        value: text.slice(lastIndex, mentionStart),
      });
    }

    segments.push({
      type: "mention",
      value: fullMention,
      handle,
      isUser: handle === "user",
    });

    lastIndex = mentionStart + fullMention.length;
  }

  if (lastIndex < text.length) {
    segments.push({
      type: "text",
      value: text.slice(lastIndex),
    });
  }

  return segments.length > 0 ? segments : [{ type: "text", value: text }];
}
