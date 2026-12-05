import { useState } from "react";
import {
  Ban,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  ExternalLink,
  GitBranch,
  Ticket as TicketIcon,
} from "lucide-react";
import type { Ticket } from "../api/types";
import { MarkdownBody } from "./MarkdownBody";

export interface TicketsPanelProps {
  tickets: Ticket[];
}

const CLOSED_TICKET_STATUSES = new Set(["done", "closed", "cancelled"]);

/**
 * Validates that an external ticket URL uses an explicit `http://` or `https://` scheme
 * so untrusted tracker URLs (`javascript:`, `data:`, etc.) can never become clickable anchors.
 */
export function sanitizeExternalUrl(url: string | null | undefined): string | null {
  if (!url) return null;
  const trimmed = url.trim();
  if (!trimmed || !/^https?:\/\//i.test(trimmed)) {
    return null;
  }
  return trimmed;
}

function hasExpandableContent(ticket: Ticket, safeUrl: string | null): boolean {
  return Boolean(
    ticket.body ||
      ticket.parent_id ||
      ticket.blocked_by.length > 0 ||
      ticket.assignees.length > 0 ||
      ticket.labels.length > 0 ||
      safeUrl ||
      ticket.kind === "node" ||
      ticket.priority !== "normal",
  );
}

export function TicketsPanel({ tickets }: TicketsPanelProps) {
  const [showIcebox, setShowIcebox] = useState(true);
  const [showClosed, setShowClosed] = useState(false);
  const [expandedId, setExpandedId] = useState<string | null>(null);

  const openTickets = tickets.filter(
    (t) => !CLOSED_TICKET_STATUSES.has(t.status) && t.status !== "icebox",
  );
  const iceboxTickets = tickets.filter((t) => t.status === "icebox");

  const visible = tickets.filter((t) => {
    if (CLOSED_TICKET_STATUSES.has(t.status)) return showClosed;
    if (t.status === "icebox") return showIcebox;
    return true;
  });

  return (
    <section className="panel tickets-panel" aria-label="Tickets">
      <div className="panel__header">
        <div className="panel__title">
          <TicketIcon size={15} />
          <h2>Tickets</h2>
          <span className="pill pill--count">{openTickets.length} open</span>
          {iceboxTickets.length > 0 && (
            <span className="pill pill--count pill--ticket-icebox">
              {iceboxTickets.length} icebox
            </span>
          )}
        </div>
        <div className="tickets-panel__toggles">
          <label className="toggle-label">
            <input
              type="checkbox"
              checked={showIcebox}
              onChange={(e) => setShowIcebox(e.target.checked)}
            />
            <span>Show icebox</span>
          </label>
          <label className="toggle-label">
            <input
              type="checkbox"
              checked={showClosed}
              onChange={(e) => setShowClosed(e.target.checked)}
            />
            <span>Show done</span>
          </label>
        </div>
      </div>

      {visible.length === 0 ? (
        <div className="empty-state empty-state--compact">
          No {showClosed ? "" : "open "}tickets yet. Message{" "}
          <span className="mention-chip">@director</span> in{" "}
          <span className="mono">#intake</span> to groom work.
        </div>
      ) : (
        <div className="tickets-list">
          {visible.map((t) => {
            const safeUrl = sanitizeExternalUrl(t.external_url);
            const expandable = hasExpandableContent(t, safeUrl);
            const expanded = expandable && expandedId === t.id;
            const isIcebox = t.status === "icebox";
            const showPriorityBadge =
              t.priority === "urgent" ||
              t.priority === "high" ||
              t.priority === "low";
            const hasBlockers = t.blocked_by.length > 0;
            const isBlocked = hasBlockers && !t.blockers_resolved;

            return (
              <div
                key={t.id}
                className={`ticket-row${isIcebox ? " ticket-row--icebox" : ""}`}
              >
                <div className="ticket-row__header">
                  <button
                    type="button"
                    className="ticket-row__summary"
                    onClick={() => {
                      if (expandable) {
                        setExpandedId(expanded ? null : t.id);
                      }
                    }}
                    aria-expanded={expandable ? expanded : undefined}
                  >
                    <span className="ticket-row__left">
                      {expanded ? (
                        <ChevronDown size={14} />
                      ) : (
                        <ChevronRight size={14} />
                      )}
                      <span className="mono ticket-row__id">{t.id}</span>
                      {t.kind === "node" && (
                        <span className="pill pill--ticket-node">node</span>
                      )}
                      {showPriorityBadge && (
                        <span
                          className={`pill pill--priority pill--priority-${t.priority}`}
                        >
                          {t.priority}
                        </span>
                      )}
                      <span className="ticket-row__title">{t.title}</span>
                      {t.parent_id && (
                        <span
                          className="ticket-row__parent mono"
                          title={`Parent integration node: ${t.parent_id}`}
                        >
                          ↳ {t.parent_id}
                        </span>
                      )}
                    </span>
                    <span className="ticket-row__right">
                      {t.labels.length > 0 && (
                        <span className="ticket-row__chips">
                          {t.labels.map((label) => (
                            <span key={label} className="ticket-label">
                              {label}
                            </span>
                          ))}
                        </span>
                      )}
                      {t.assignees.length > 0 && (
                        <span className="ticket-row__chips">
                          {t.assignees.map((assignee) => (
                            <span
                              key={assignee}
                              className="ticket-assignee mono"
                            >
                              @{assignee}
                            </span>
                          ))}
                        </span>
                      )}
                      {isBlocked && (
                        <span
                          className="pill pill--ticket-blocked"
                          title={`Blocked by: ${t.unresolved_blockers.join(", ")}`}
                        >
                          <Ban size={11} />
                          Blocked ({t.unresolved_blockers.length})
                        </span>
                      )}
                      {hasBlockers && t.blockers_resolved && (
                        <span
                          className="pill pill--ticket-unblocked"
                          title={`Resolved blockers: ${t.blocked_by.join(", ")}`}
                        >
                          <CheckCircle2 size={11} />
                          Unblocked
                        </span>
                      )}
                      <span className="ticket-row__branch mono">
                        <GitBranch size={11} />
                        {t.target_branch}
                      </span>
                      <span
                        className={`pill pill--ticket-status pill--ticket-${t.status}`}
                      >
                        {t.status}
                      </span>
                    </span>
                  </button>
                  {safeUrl && (
                    <a
                      href={safeUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="ticket-row__ext-link"
                      aria-label={`Open external ticket ${t.id}`}
                      title={safeUrl}
                    >
                      <ExternalLink size={13} />
                    </a>
                  )}
                </div>
                {expanded && (
                  <div className="ticket-row__body">
                    <div className="ticket-row__meta">
                      <span className="ticket-meta__item">
                        <span className="ticket-meta__label">Priority:</span>{" "}
                        <span className="mono">{t.priority}</span>
                      </span>
                      <span className="ticket-meta__item">
                        <span className="ticket-meta__label">Kind:</span>{" "}
                        <span className="mono">{t.kind}</span>
                      </span>
                      {t.parent_id && (
                        <span className="ticket-meta__item">
                          <span className="ticket-meta__label">Parent:</span>{" "}
                          <span className="mono">{t.parent_id}</span>
                        </span>
                      )}
                      {t.labels.length > 0 && (
                        <span className="ticket-meta__item">
                          <span className="ticket-meta__label">Labels:</span>{" "}
                          <span>{t.labels.join(", ")}</span>
                        </span>
                      )}
                      {t.assignees.length > 0 && (
                        <span className="ticket-meta__item">
                          <span className="ticket-meta__label">Assignees:</span>{" "}
                          <span className="mono">
                            {t.assignees.map((a) => `@${a}`).join(", ")}
                          </span>
                        </span>
                      )}
                      {t.blocked_by.length > 0 && (
                        <span className="ticket-meta__item">
                          <span className="ticket-meta__label">
                            Blocked by:
                          </span>{" "}
                          <span className="mono">
                            {t.blocked_by.join(", ")}
                          </span>{" "}
                          <span>
                            (
                            {t.blockers_resolved
                              ? "resolved"
                              : `unresolved: ${t.unresolved_blockers.join(", ")}`}
                            )
                          </span>
                        </span>
                      )}
                      {safeUrl && (
                        <span className="ticket-meta__item">
                          <span className="ticket-meta__label">External:</span>{" "}
                          <a
                            href={safeUrl}
                            target="_blank"
                            rel="noopener noreferrer"
                            className="ticket-meta__link"
                          >
                            {safeUrl}
                          </a>
                        </span>
                      )}
                    </div>
                    {t.body && (
                      <MarkdownBody content={t.body} highlightMentions={false} />
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </section>
  );
}
