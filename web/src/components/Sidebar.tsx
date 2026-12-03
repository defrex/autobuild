import { useState } from "react";
import {
  Activity,
  AlertTriangle,
  Bell,
  BellOff,
  ChevronDown,
  ChevronRight,
  GitBranch,
  GitMerge,
  Hash,
  LayoutGrid,
  Radio,
  X,
} from "lucide-react";
import type {
  Build,
  ConnectionStatus,
  OverviewChannel,
  OverviewResponse,
} from "../api/types";
import type { UseNotificationsResult } from "../hooks/useNotifications";
import type { AppRoute } from "../utils/routing";

export interface SidebarProps {
  overview: OverviewResponse | null;
  connectionStatus: ConnectionStatus;
  route: AppRoute;
  notifications: UseNotificationsResult;
  mobileOpen: boolean;
  onCloseMobile: () => void;
  onNavigate: (route: AppRoute) => void;
}

const FINISHED_STATUSES = new Set(["merged", "aborted"]);

function connectionLabel(status: ConnectionStatus): string {
  switch (status) {
    case "live":
      return "Live";
    case "connecting":
      return "Connecting";
    case "reconnecting":
      return "Reconnecting";
    case "offline":
      return "Offline";
  }
}

export function Sidebar({
  overview,
  connectionStatus,
  route,
  notifications,
  mobileOpen,
  onCloseMobile,
  onNavigate,
}: SidebarProps) {
  const [showFinishedChannels, setShowFinishedChannels] = useState(false);

  const buildsById = new Map<string, Build>();
  for (const b of overview?.builds ?? []) {
    buildsById.set(b.id, b);
  }

  const activeTurnCountByBuild = new Map<string, number>();
  for (const run of overview?.active_turn_runs ?? []) {
    if (run.build_id) {
      activeTurnCountByBuild.set(
        run.build_id,
        (activeTurnCountByBuild.get(run.build_id) ?? 0) + 1,
      );
    }
  }

  const repoChannels = (overview?.channels ?? []).filter(
    (c) => c.kind === "repo",
  );
  const buildChannels = (overview?.channels ?? []).filter(
    (c) => c.kind !== "repo",
  );

  const activeBuildChannels: OverviewChannel[] = [];
  const finishedBuildChannels: OverviewChannel[] = [];
  for (const ch of buildChannels) {
    const build = ch.build_id ? buildsById.get(ch.build_id) : undefined;
    if (build && FINISHED_STATUSES.has(build.status)) {
      finishedBuildChannels.push(ch);
    } else {
      activeBuildChannels.push(ch);
    }
  }

  const handleSelect = (next: AppRoute) => {
    onNavigate(next);
    onCloseMobile();
  };

  const notifTitle = !notifications.supported
    ? "Browser notifications unsupported"
    : notifications.permission === "denied"
      ? "Notifications blocked in browser settings"
      : notifications.enabled
        ? "Notifications enabled for #escalations & @user (click to disable)"
        : "Enable browser notifications for #escalations & @user";

  const renderChannelRow = (ch: OverviewChannel) => {
    const isActive =
      route.view === "channel" && route.channelId === ch.id;
    const liveTurns = ch.build_id
      ? (activeTurnCountByBuild.get(ch.build_id) ?? 0)
      : 0;
    const build = ch.build_id ? buildsById.get(ch.build_id) : undefined;
    const isEscalation = ch.attention_reasons.includes("escalation");
    const isMerge = ch.attention_reasons.includes("merge");
    const hasMention = ch.mention_count > 0;

    return (
      <button
        key={ch.id}
        type="button"
        className={[
          "sidebar__item",
          isActive ? "sidebar__item--active" : "",
          ch.unread_count > 0 ? "sidebar__item--unread" : "",
        ]
          .filter(Boolean)
          .join(" ")}
        onClick={() =>
          handleSelect({
            view: "channel",
            channelId: ch.id,
            buildSlug: build?.slug,
            openBuildPanel: Boolean(build),
          })
        }
      >
        <span className="sidebar__item-left">
          {ch.id === "escalations" ? (
            <AlertTriangle size={14} className="sidebar__icon sidebar__icon--rose" />
          ) : ch.id === "merges" ? (
            <GitMerge size={14} className="sidebar__icon sidebar__icon--amber" />
          ) : (
            <Hash size={14} className="sidebar__icon" />
          )}
          <span className="sidebar__item-name">{ch.id}</span>
        </span>
        <span className="sidebar__item-badges">
          {liveTurns > 0 && (
            <span
              className="sidebar__pulse"
              title={`${liveTurns} active ${liveTurns === 1 ? "turn" : "turns"}`}
            >
              <Radio size={11} />
            </span>
          )}
          {hasMention && (
            <span className="badge badge--mention">@{ch.mention_count}</span>
          )}
          {isEscalation && ch.unread_count > 0 ? (
            <span className="badge badge--rose">{ch.unread_count}</span>
          ) : isMerge && ch.unread_count > 0 ? (
            <span className="badge badge--amber">{ch.unread_count}</span>
          ) : ch.unread_count > 0 ? (
            <span className="badge badge--muted">{ch.unread_count}</span>
          ) : null}
        </span>
      </button>
    );
  };

  return (
    <>
      {mobileOpen && (
        <div
          className="sidebar-backdrop"
          onClick={onCloseMobile}
          aria-hidden="true"
        />
      )}
      <aside
        className={`sidebar${mobileOpen ? " sidebar--open" : ""}`}
        aria-label="Workspace navigation"
      >
        <div className="sidebar__header">
          <div className="sidebar__brand">
            <div className="sidebar__brand-top">
              <span className="sidebar__repo">
                {overview?.repo_name || "Autobuild"}
              </span>
              <button
                type="button"
                className="icon-btn sidebar__mobile-close"
                onClick={onCloseMobile}
                aria-label="Close sidebar"
              >
                <X size={16} />
              </button>
            </div>
            <div className="sidebar__meta-row">
              {overview?.base_branch && (
                <span className="sidebar__branch mono" title="Base branch">
                  <GitBranch size={11} />
                  {overview.base_branch}
                </span>
              )}
              {overview?.director_mode && (
                <span className="pill pill--mode" title="Director mode">
                  {overview.director_mode}
                </span>
              )}
            </div>
          </div>

          <div className="sidebar__status-bar">
            <span
              className={`conn-indicator conn-indicator--${connectionStatus}`}
              data-testid="connection-status"
            >
              <span className="conn-indicator__dot" />
              {connectionLabel(connectionStatus)}
            </span>

            <button
              type="button"
              className={[
                "notif-btn",
                notifications.enabled ? "notif-btn--on" : "",
                notifications.permission === "denied" || !notifications.supported
                  ? "notif-btn--muted"
                  : "",
              ]
                .filter(Boolean)
                .join(" ")}
              onClick={() => void notifications.toggle()}
              title={notifTitle}
              aria-label={notifTitle}
              aria-pressed={notifications.enabled}
              data-testid="notification-toggle"
            >
              {notifications.enabled ? (
                <Bell size={13} />
              ) : (
                <BellOff size={13} />
              )}
              <span>
                {!notifications.supported
                  ? "N/A"
                  : notifications.permission === "denied"
                    ? "Blocked"
                    : notifications.enabled
                      ? "Alerts on"
                      : "Alerts off"}
              </span>
            </button>
          </div>
        </div>

        <nav className="sidebar__nav">
          <button
            type="button"
            className={`sidebar__item sidebar__item--overview${
              route.view === "overview" ? " sidebar__item--active" : ""
            }`}
            onClick={() => handleSelect({ view: "overview" })}
          >
            <span className="sidebar__item-left">
              <LayoutGrid size={15} className="sidebar__icon" />
              <span className="sidebar__item-name">Overview</span>
            </span>
            {(overview?.active_turn_runs.length ?? 0) > 0 && (
              <span className="badge badge--sky">
                <Activity size={11} />
                {overview?.active_turn_runs.length}
              </span>
            )}
          </button>

          <div className="sidebar__section">
            <div className="sidebar__section-title">Channels</div>
            <div className="sidebar__list">
              {repoChannels.map(renderChannelRow)}
            </div>
          </div>

          <div className="sidebar__section">
            <div className="sidebar__section-title">
              Active Builds ({activeBuildChannels.length})
            </div>
            <div className="sidebar__list">
              {activeBuildChannels.length === 0 ? (
                <div className="sidebar__empty">No active builds</div>
              ) : (
                activeBuildChannels.map(renderChannelRow)
              )}
            </div>
          </div>

          {finishedBuildChannels.length > 0 && (
            <div className="sidebar__section">
              <button
                type="button"
                className="sidebar__section-toggle"
                onClick={() => setShowFinishedChannels((v) => !v)}
                aria-expanded={showFinishedChannels}
              >
                {showFinishedChannels ? (
                  <ChevronDown size={13} />
                ) : (
                  <ChevronRight size={13} />
                )}
                <span>Finished Builds ({finishedBuildChannels.length})</span>
              </button>
              {showFinishedChannels && (
                <div className="sidebar__list">
                  {finishedBuildChannels.map(renderChannelRow)}
                </div>
              )}
            </div>
          )}
        </nav>
      </aside>
    </>
  );
}
