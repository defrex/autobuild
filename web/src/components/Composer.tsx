import React, { useEffect, useRef, useState } from "react";
import { Send } from "lucide-react";

export interface ComposerProps {
  /**
   * Optional scope identifier (e.g. `channelId` or `${channelId}:thread:${id}`)
   * used to isolate draft text, in-flight submission status, error state, and
   * async completion/focus handling across channel or thread navigation.
   */
  scopeKey?: string;
  placeholder: string;
  submitLabel?: string;
  compact?: boolean;
  onSubmit: (body: string) => Promise<void>;
  autoFocus?: boolean;
}

interface ScopeState {
  body: string;
  submitting: boolean;
  error: string | null;
}

const DEFAULT_SCOPE_KEY = "__default__";

const EMPTY_SCOPE_STATE: ScopeState = {
  body: "",
  submitting: false,
  error: null,
};

export function Composer({
  scopeKey,
  placeholder,
  submitLabel = "Send",
  compact = false,
  onSubmit,
  autoFocus = false,
}: ComposerProps) {
  const activeScope = scopeKey ?? DEFAULT_SCOPE_KEY;
  const [stateByScope, setStateByScope] = useState<Map<string, ScopeState>>(
    () => new Map(),
  );
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const mountedRef = useRef(true);
  const activeScopeRef = useRef(activeScope);
  activeScopeRef.current = activeScope;
  const inFlightScopesRef = useRef(new Set<string>());

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const current = stateByScope.get(activeScope) ?? EMPTY_SCOPE_STATE;
  const { body, submitting, error } = current;

  const updateScope = (
    scope: string,
    updater: (prev: ScopeState) => ScopeState,
  ) => {
    if (!mountedRef.current) {
      return;
    }
    setStateByScope((prev) => {
      const next = new Map(prev);
      next.set(scope, updater(prev.get(scope) ?? EMPTY_SCOPE_STATE));
      return next;
    });
  };

  const handleSend = async () => {
    const sendScope = activeScope;
    const trimmed = body.trim();
    if (!trimmed || submitting || inFlightScopesRef.current.has(sendScope)) {
      return;
    }
    inFlightScopesRef.current.add(sendScope);
    updateScope(sendScope, (prev) => ({
      ...prev,
      submitting: true,
      error: null,
    }));
    try {
      await onSubmit(trimmed);
      updateScope(sendScope, (prev) => ({
        ...prev,
        body: "",
      }));
    } catch (err) {
      // Preserve draft on send failure so user never loses typed text.
      const message =
        err instanceof Error ? err.message : "Failed to send message";
      updateScope(sendScope, (prev) => ({
        ...prev,
        error: message,
      }));
    } finally {
      inFlightScopesRef.current.delete(sendScope);
      updateScope(sendScope, (prev) => ({
        ...prev,
        submitting: false,
      }));
      if (mountedRef.current && activeScopeRef.current === sendScope) {
        textareaRef.current?.focus();
      }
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
        onChange={(e) => {
          const nextBody = e.target.value;
          updateScope(activeScope, (prev) => ({
            ...prev,
            body: nextBody,
          }));
        }}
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
