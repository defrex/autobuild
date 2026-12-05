import { useMemo, useState } from "react";
import {
  Activity,
  AlertTriangle,
  GitMerge,
  Layers,
  MessageSquare,
} from "lucide-react";
import type { OverviewResponse, Ticket, TurnRun } from "../api/types";
import { getBuildTelemetry } from "../utils/format";
import { BuildCard } from "./BuildCard";
import { RunnerOverridesCard } from "./RunnerOverridesCard";
import { TicketsPanel } from "./TicketsPanel";

export interface OverviewViewProps {
  overview: OverviewResponse;
  nowMs: number;
  onSelectBuild: (slug: string) => void;
  onSelectChannel: (channelId: string) => void;
  onOpenReceipt: (receiptId: string) => void;
  onOpenTurn: (turnId: string) => void;
}

const FINISHED_STATUSES = new Set(["merged", "aborted"]);

export function OverviewView({
  overview,
  nowMs,
  onSelectBuild,
  onSelectChannel,
  onOpenReceipt,
  onOpenTurn,
}: OverviewViewProps) {
  const [showFinished, setShowFinished] = useState(false);
  const [statusFilter, setStatusFilter] = useState<string>("all");

  const ticketsById = useMemo(() => {
    const map = new Map<string, Ticket>();
    for (const t of overview.tickets) {
      map.set(t.id, t);
    }
    return map;
  }, [overview.tickets]);

  const activeRunsByBuild = useMemo(() => {
    const map = new Map<string, TurnRun[]>();
    for (const run of overview.active_turn_runs) {
      if (!run.build_id) {
        continue;
      }
      const list = map.get(run.build_id) ?? [];
      list.push(run);
      map.set(run.build_id, list);
    }
    return map;
  }, [overview.active_turn_runs]);

  const unreadByBuildId = useMemo(() => {
    const map = new Map<string, number>();
    for (const ch of overview.channels) {
      if (ch.build_id) {
        map.set(ch.build_id, ch.unread_count);
      }
    }
    return map;
  }, [overview.channels]);

  const escalationsUnread =
    overview.channels.find((c) => c.id === "escalations")?.unread_count ?? 0;
  const mergesUnread =
    overview.channels.find((c) => c.id === "merges")?.unread_count ?? 0;

  const activeBuildsCount = overview.builds.filter(
    (b) => !FINISHED_STATUSES.has(b.status),
  ).length;
  const blockedBuildsCount = overview.builds.filter(
    (b) => b.status === "blocked",
  ).length;
  const readyToMergeCount = overview.builds.filter(
    (b) => b.status === "ready_to_merge",
  ).length;

  const visibleBuilds = overview.builds.filter((b) => {
    if (!showFinished && FINISHED_STATUSES.has(b.status)) {
      return false;
    }
    if (statusFilter !== "all" && b.status !== statusFilter) {
      return false;
    }
    return true;
  });

  const nonBuildActiveRuns = overview.active_turn_runs.filter(
    (r) => !r.build_id,
  );

  return (
    <div className="overview-view">
      <header className="view-header">
        <div>
          <h1 className="view-header__title">Build & Ticket Overview</h1>
          <p className="view-header__subtitle">
            Steer <span className="mention-chip">@director</span> or{" "}
            <span className="mention-chip">@lead</span> through channel messages
          </p>
        </div>
        <div className="view-header__actions">
          <button
            type="button"
            className="btn btn--ghost btn--sm"
            onClick={() => onSelectChannel("general")}
          >
            <MessageSquare size={14} />
            <span>#general</span>
          </button>
          <button
            type="button"
            className={`btn btn--sm ${
              mergesUnread > 0 ? "btn--amber" : "btn--ghost"
            }`}
            onClick={() => onSelectChannel("merges")}
          >
            <GitMerge size={14} />
            <span>#merges</span>
            {mergesUnread > 0 && (
              <span className="badge badge--amber">{mergesUnread}</span>
            )}
          </button>
          <button
            type="button"
            className={`btn btn--sm ${
              escalationsUnread > 0 ? "btn--rose" : "btn--ghost"
            }`}
            onClick={() => onSelectChannel("escalations")}
          >
            <AlertTriangle size={14} />
            <span>#escalations</span>
            {escalationsUnread > 0 && (
              <span className="badge badge--rose">{escalationsUnread}</span>
            )}
          </button>
        </div>
      </header>

      <section className="kpi-strip" aria-label="Operational metrics">
        <div className="kpi-card">
          <div className="kpi-card__label">Active Builds</div>
          <div className="kpi-card__value">{activeBuildsCount}</div>
        </div>
        <div className="kpi-card">
          <div className="kpi-card__label">Running Agents</div>
          <div className="kpi-card__value kpi-card__value--sky">
            {overview.active_turn_runs.length}
          </div>
        </div>
        <div className="kpi-card">
          <div className="kpi-card__label">Ready to Merge</div>
          <div className="kpi-card__value kpi-card__value--emerald">
            {readyToMergeCount}
          </div>
        </div>
        <div className="kpi-card">
          <div className="kpi-card__label">Blocked</div>
          <div
            className={`kpi-card__value${
              blockedBuildsCount > 0 ? " kpi-card__value--rose" : ""
            }`}
          >
            {blockedBuildsCount}
          </div>
        </div>
        <div className="kpi-card">
          <div className="kpi-card__label">Pending Wakes</div>
          <div className="kpi-card__value">{overview.pending_wake_count}</div>
        </div>
      </section>

      {nonBuildActiveRuns.length > 0 && (
        <section className="live-strip" aria-label="Repo-level active agents">
          <Activity size={14} className="live-strip__icon" />
          <span className="live-strip__label">Repo agents running:</span>
          <div className="live-strip__pills">
            {nonBuildActiveRuns.map((run) => (
              <button
                key={run.id}
                type="button"
                className="live-agent-pill"
                onClick={() => onOpenTurn(run.id)}
              >
                <span>{run.actor}</span>
                <span className="mono">{run.runner}</span>
                {run.override_scope && (
                  <span className="badge badge--amber">
                    override: {run.override_scope}
                  </span>
                )}
              </button>
            ))}
          </div>
        </section>
      )}

      <RunnerOverridesCard
        overrides={overview.runner_overrides ?? []}
        hold={overview.director_fallback_hold}
        nowMs={nowMs}
      />

      <section className="builds-section" aria-label="Builds">
        <div className="section-toolbar">
          <div className="section-toolbar__left">
            <Layers size={15} />
            <h2>Builds</h2>
            <span className="pill pill--count">{visibleBuilds.length}</span>
          </div>
          <div className="section-toolbar__controls">
            <div className="filter-pills" role="group" aria-label="Filter builds">
              {[
                ["all", "All"],
                ["active", "Active"],
                ["waiting", "Waiting"],
                ["blocked", "Blocked"],
                ["ready_to_merge", "Ready"],
              ].map(([value, label]) => (
                <button
                  key={value}
                  type="button"
                  className={`filter-pill${
                    statusFilter === value ? " filter-pill--active" : ""
                  }`}
                  onClick={() => setStatusFilter(value)}
                >
                  {label}
                </button>
              ))}
            </div>
            <label className="toggle-label">
              <input
                type="checkbox"
                checked={showFinished}
                onChange={(e) => setShowFinished(e.target.checked)}
                data-testid="toggle-completed-builds"
              />
              <span>Show completed/aborted</span>
            </label>
          </div>
        </div>

        {visibleBuilds.length === 0 ? (
          <div className="empty-state">
            No builds match the current filter. Message{" "}
            <span className="mention-chip">@director</span> in{" "}
            <span className="mono">#general</span> or{" "}
            <span className="mono">#intake</span> to start a build.
          </div>
        ) : (
          <div className="builds-grid">
            {visibleBuilds.map((build) => (
              <BuildCard
                key={build.id}
                build={build}
                ticket={
                  build.ticket_id ? ticketsById.get(build.ticket_id) : undefined
                }
                telemetry={getBuildTelemetry(overview, build.id)}
                activeRuns={activeRunsByBuild.get(build.id) ?? []}
                nowMs={nowMs}
                unreadCount={unreadByBuildId.get(build.id) ?? 0}
                onSelectBuild={onSelectBuild}
                onOpenReceipt={onOpenReceipt}
                onOpenTurn={onOpenTurn}
              />
            ))}
          </div>
        )}
      </section>

      <TicketsPanel tickets={overview.tickets} />
    </div>
  );
}
