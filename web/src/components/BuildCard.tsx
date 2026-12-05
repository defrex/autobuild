import {
  AlertCircle,
  CheckCircle2,
  Clock,
  Cpu,
  GitBranch,
  Radio,
  ShieldAlert,
  ShieldQuestion,
  XCircle,
} from "lucide-react";
import type { Build, BuildTelemetry, Ticket, TurnRun } from "../api/types";
import {
  formatDuration,
  formatElapsedSince,
  formatPrBadge,
  formatTokens,
  shortActorLabel,
  shortSha,
  verifyBadgeLabel,
  verifyBadgeState,
} from "../utils/format";

export interface BuildCardProps {
  build: Build;
  ticket?: Ticket;
  telemetry: BuildTelemetry;
  activeRuns: TurnRun[];
  nowMs: number;
  unreadCount: number;
  onSelectBuild: (slug: string) => void;
  onOpenReceipt: (receiptId: string) => void;
  onOpenTurn: (turnId: string) => void;
}

export function BuildCard({
  build,
  ticket,
  telemetry,
  activeRuns,
  nowMs,
  unreadCount,
  onSelectBuild,
  onOpenReceipt,
  onOpenTurn,
}: BuildCardProps) {
  const verifyState = verifyBadgeState(build);
  const verifyText = verifyBadgeLabel(verifyState);
  const budgetPct =
    build.turns_budget > 0
      ? Math.min(100, Math.round((build.turns_used / build.turns_budget) * 100))
      : 0;

  const VerifyIcon =
    verifyState === "verified"
      ? CheckCircle2
      : verifyState === "failed"
        ? XCircle
        : verifyState === "stale" || verifyState === "dirty"
          ? ShieldAlert
          : ShieldQuestion;

  return (
    <article
      className={`build-card build-card--${build.status}`}
      data-testid={`build-card-${build.slug}`}
    >
      <div className="build-card__top">
        <button
          type="button"
          className="build-card__title-btn"
          onClick={() => onSelectBuild(build.slug)}
        >
          <div className="build-card__slug-row">
            <span className="build-card__slug mono">{build.slug}</span>
            {build.ticket_id && (
              <span className="pill pill--ticket mono">{build.ticket_id}</span>
            )}
            {formatPrBadge(build) && (
              <span
                className={`pill pill--pr pill--pr-${build.pr_state ?? "linked"} mono`}
                data-testid={`pr-badge-${build.slug}`}
              >
                {formatPrBadge(build)}
              </span>
            )}
            {unreadCount > 0 && (
              <span className="badge badge--sky">{unreadCount} new</span>
            )}
          </div>
          {ticket && (
            <div className="build-card__ticket-title">{ticket.title}</div>
          )}
        </button>

        <div className="build-card__pills">
          <span className={`pill pill--status pill--status-${build.status}`}>
            {build.status}
          </span>
          <span className="pill pill--stage">{build.stage}</span>
        </div>
      </div>

      {build.summary && (
        <p className="build-card__summary">{build.summary}</p>
      )}

      {build.blocked_reason && (
        <div className="build-card__blocked">
          <AlertCircle size={14} />
          <span>{build.blocked_reason}</span>
        </div>
      )}

      {activeRuns.length > 0 && (
        <div className="build-card__live-row">
          {activeRuns.map((run) => (
            <button
              key={run.id}
              type="button"
              className="live-agent-pill"
              onClick={() => onOpenTurn(run.id)}
              title={`Open live stream for ${run.actor} (${run.runner})`}
              data-testid={`live-turn-${run.id}`}
            >
              <Radio size={12} className="live-agent-pill__icon" />
              <span>{shortActorLabel(run.actor)}</span>
              <span className="live-agent-pill__sep">·</span>
              <span className="mono">
                {formatElapsedSince(run.started_at, nowMs)}
              </span>
            </button>
          ))}
        </div>
      )}

      <div className="build-card__metrics">
        <div className="build-card__verify-slot">
          {build.verify_receipt_id ? (
            <button
              type="button"
              className={`verify-badge verify-badge--${verifyState}`}
              onClick={() => onOpenReceipt(build.verify_receipt_id!)}
              data-verify-state={verifyState}
              title={`Inspect Verify Receipt ${build.verify_receipt_id}`}
            >
              <VerifyIcon size={13} />
              <span>{verifyText}</span>
              {build.verify_sha && (
                <span className="mono verify-badge__sha">
                  {shortSha(build.verify_sha)}
                </span>
              )}
            </button>
          ) : (
            <span
              className={`verify-badge verify-badge--${verifyState} verify-badge--static`}
              data-verify-state={verifyState}
            >
              <VerifyIcon size={13} />
              <span>{verifyText}</span>
            </span>
          )}
        </div>

        <div className="build-card__stats">
          <span className="stat-chip" title="Recorded turn duration total">
            <Clock size={12} />
            <span className="mono">
              {telemetry.turn_count > 0
                ? formatDuration(telemetry.total_duration_ms)
                : "0s"}
            </span>
          </span>
          <span className="stat-chip" title="Total reported tokens">
            <Cpu size={12} />
            <span className="mono">
              {formatTokens(telemetry.total_tokens)} tok
            </span>
          </span>
          {build.head_sha && (
            <span className="stat-chip mono" title={`HEAD ${build.head_sha}`}>
              <GitBranch size={12} />
              {shortSha(build.head_sha)}
            </span>
          )}
        </div>
      </div>

      <div className="build-card__budget">
        <div className="build-card__budget-label">
          <span>Turns</span>
          <span className="mono">
            {build.turns_used}/{build.turns_budget}
          </span>
        </div>
        <div className="progress-track">
          <div
            className={`progress-fill${
              budgetPct >= 85 ? " progress-fill--warn" : ""
            }`}
            style={{ width: `${budgetPct}%` }}
          />
        </div>
      </div>
    </article>
  );
}
