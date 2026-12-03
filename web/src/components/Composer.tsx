import React, { useRef, useState } from "react";
import { Send } from "lucide-react";

export interface ComposerProps {
  placeholder: string;
  submitLabel?: string;
  compact?: boolean;
  onSubmit: (body: string) => Promise<void>;
  autoFocus?: boolean;
}

export function Composer({
  placeholder,
  submitLabel = "Send",
  compact = false,
  onSubmit,
  autoFocus = false,
}: ComposerProps) {
  const [body, setBody] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);

  const handleSend = async () => {
    const trimmed = body.trim();
    if (!trimmed || submitting) {
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      await onSubmit(trimmed);
      setBody("");
    } catch (err) {
      // Preserve draft on send failure so user never loses typed text.
      setError(err instanceof Error ? err.message : "Failed to send message");
    } finally {
      setSubmitting(false);
      textareaRef.current?.focus();
    }
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
      e.preventDefault();
      void handleSend();
    }
  };

  return (
    <div className={`composer${compact ? " composer--compact" : ""}`}>
      <textarea
        ref={textareaRef}
        className="composer__input"
        value={body}
        onChange={(e) => setBody(e.target.value)}
        onKeyDown={handleKeyDown}
        placeholder={placeholder}
        rows={compact ? 2 : 3}
        disabled={submitting}
        autoFocus={autoFocus}
        aria-label={placeholder}
      />
      <div className="composer__footer">
        <div className="composer__meta">
          <span className="composer__as">
            Posting as <strong>user</strong>
          </span>
          <span className="composer__hint">Cmd/Ctrl+Enter to send</span>
          {error && (
            <span className="composer__error" role="alert">
              {error}
            </span>
          )}
        </div>
        <button
          type="button"
          className="btn btn--primary btn--sm"
          disabled={submitting || body.trim().length === 0}
          onClick={() => void handleSend()}
        >
          <Send size={13} />
          <span>{submitting ? "Sending..." : submitLabel}</span>
        </button>
      </div>
    </div>
  );
}
