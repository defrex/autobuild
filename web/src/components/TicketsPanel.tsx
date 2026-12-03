import { useState } from "react";
import { ChevronDown, ChevronRight, GitBranch, Ticket as TicketIcon } from "lucide-react";
import type { Ticket } from "../api/types";
import { MarkdownBody } from "./MarkdownBody";

export interface TicketsPanelProps {
  tickets: Ticket[];
}

const CLOSED_TICKET_STATUSES = new Set(["done", "closed", "cancelled"]);

export function TicketsPanel({ tickets }: TicketsPanelProps) {
  const [showClosed, setShowClosed] = useState(false);
  const [expandedId, setExpandedId] = useState<string | null>(null);

  const openTickets = tickets.filter(
    (t) => !CLOSED_TICKET_STATUSES.has(t.status),
  );
  const visible = showClosed ? tickets : openTickets;

  return (
    <section className="panel tickets-panel" aria-label="Local tickets">
      <div className="panel__header">
        <div className="panel__title">
          <TicketIcon size={15} />
          <h2>Tickets</h2>
          <span className="pill pill--count">{openTickets.length} open</span>
        </div>
        <label className="toggle-label">
          <input
            type="checkbox"
            checked={showClosed}
            onChange={(e) => setShowClosed(e.target.checked)}
          />
          <span>Show done</span>
        </label>
      </div>

      {visible.length === 0 ? (
        <div className="empty-state empty-state--compact">
          No {showClosed ? "" : "open "}local tickets yet. Message{" "}
          <span className="mention-chip">@director</span> in{" "}
          <span className="mono">#intake</span> to groom work.
        </div>
      ) : (
        <div className="tickets-list">
          {visible.map((t) => {
            const expanded = expandedId === t.id;
            return (
              <div key={t.id} className="ticket-row">
                <button
                  type="button"
                  className="ticket-row__summary"
                  onClick={() => setExpandedId(expanded ? null : t.id)}
                  aria-expanded={expanded}
                >
                  <span className="ticket-row__left">
                    {expanded ? (
                      <ChevronDown size={14} />
                    ) : (
                      <ChevronRight size={14} />
                    )}
                    <span className="mono ticket-row__id">{t.id}</span>
                    <span className="ticket-row__title">{t.title}</span>
                  </span>
                  <span className="ticket-row__right">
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
                {expanded && t.body && (
                  <div className="ticket-row__body">
                    <MarkdownBody content={t.body} highlightMentions={false} />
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
