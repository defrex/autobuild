import { useCallback, useEffect, useMemo, useState } from "react";
import { Menu } from "lucide-react";
import { ChannelView } from "./components/ChannelView";
import { OverviewView } from "./components/OverviewView";
import { ReceiptInspector } from "./components/ReceiptInspector";
import { Sidebar } from "./components/Sidebar";
import { TurnInspector } from "./components/TurnInspector";
import { useBoardSync } from "./hooks/useBoardSync";
import { useNotifications } from "./hooks/useNotifications";
import { useNowTick } from "./hooks/useNowTick";
import { parseRoute, routeToPath, type AppRoute } from "./utils/routing";

export function App() {
  const [route, setRoute] = useState<AppRoute>(() =>
    parseRoute(window.location.pathname),
  );
  const [mobileMenuOpen, setMobileMenuOpen] = useState(false);
  const [inspectedTurnId, setInspectedTurnId] = useState<string | null>(null);
  const [inspectedReceiptId, setInspectedReceiptId] = useState<string | null>(
    null,
  );

  const boardSync = useBoardSync();
  const notifications = useNotifications();
  const hasActiveTurns =
    (boardSync.overview?.active_turn_runs.length ?? 0) > 0;
  const nowMs = useNowTick(hasActiveTurns);

  const navigate = useCallback((next: AppRoute) => {
    setRoute(next);
    const nextPath = routeToPath(next);
    if (window.location.pathname !== nextPath) {
      window.history.pushState(null, "", nextPath);
    }
  }, []);

  useEffect(() => {
    const onPopState = () => {
      setRoute(parseRoute(window.location.pathname));
    };
    window.addEventListener("popstate", onPopState);
    return () => window.removeEventListener("popstate", onPopState);
  }, []);

  // Desktop notifications for #escalations and @user mentions while unfocused/hidden.
  const notifyIfNeeded = notifications.notifyIfNeeded;
  const subscribeMessages = boardSync.subscribeMessages;
  useEffect(() => {
    return subscribeMessages((msg) => {
      notifyIfNeeded(msg, (channelId) => {
        const buildSlug = channelId.startsWith("build-")
          ? channelId.slice("build-".length)
          : undefined;
        navigate({
          view: "channel",
          channelId,
          buildSlug,
          openBuildPanel: Boolean(buildSlug),
        });
      });
    });
  }, [subscribeMessages, notifyIfNeeded, navigate]);

  const handleSelectBuild = useCallback(
    (slug: string) => {
      navigate({
        view: "channel",
        channelId: `build-${slug}`,
        buildSlug: slug,
        openBuildPanel: true,
      });
    },
    [navigate],
  );

  const handleSelectChannel = useCallback(
    (channelId: string) => {
      const buildSlug = channelId.startsWith("build-")
        ? channelId.slice("build-".length)
        : undefined;
      navigate({
        view: "channel",
        channelId,
        buildSlug,
        openBuildPanel: Boolean(buildSlug),
      });
    },
    [navigate],
  );

  // Active turn runs belonging to the currently viewed channel's build.
  const currentChannelActiveRuns = useMemo(() => {
    if (route.view !== "channel" || !boardSync.overview) {
      return [];
    }
    const ch = boardSync.overview.channels.find(
      (c) => c.id === route.channelId,
    );
    if (!ch?.build_id) {
      return [];
    }
    return boardSync.overview.active_turn_runs.filter(
      (r) => r.build_id === ch.build_id,
    );
  }, [route, boardSync.overview]);

  return (
    <div className="app-shell">
      <div className="mobile-topbar">
        <button
          type="button"
          className="icon-btn"
          onClick={() => setMobileMenuOpen(true)}
          aria-label="Open navigation menu"
        >
          <Menu size={18} />
        </button>
        <span className="mobile-topbar__title">
          {route.view === "overview"
            ? boardSync.overview?.repo_name || "Autobuild"
            : `#${route.channelId}`}
        </span>
      </div>

      <Sidebar
        overview={boardSync.overview}
        connectionStatus={boardSync.connectionStatus}
        route={route}
        notifications={notifications}
        mobileOpen={mobileMenuOpen}
        onCloseMobile={() => setMobileMenuOpen(false)}
        onNavigate={navigate}
      />

      <main className="app-main">
        {route.view === "overview" ? (
          boardSync.loading && !boardSync.overview ? (
            <div className="empty-state">Loading workspace overview...</div>
          ) : boardSync.error && !boardSync.overview ? (
            <div className="empty-state">
              <p className="error-text">{boardSync.error}</p>
              <button
                type="button"
                className="btn btn--primary btn--sm"
                onClick={boardSync.refreshOverview}
              >
                Retry
              </button>
            </div>
          ) : boardSync.overview ? (
            <OverviewView
              overview={boardSync.overview}
              nowMs={nowMs}
              onSelectBuild={handleSelectBuild}
              onSelectChannel={handleSelectChannel}
              onOpenReceipt={(id) => {
                setInspectedTurnId(null);
                setInspectedReceiptId(id);
              }}
              onOpenTurn={(id) => {
                setInspectedReceiptId(null);
                setInspectedTurnId(id);
              }}
            />
          ) : null
        ) : (
          <ChannelView
            channelId={route.channelId}
            initialOpenBuildPanel={route.openBuildPanel}
            connectionStatus={boardSync.connectionStatus}
            openSeq={boardSync.openSeq}
            activeRuns={currentChannelActiveRuns}
            nowMs={nowMs}
            subscribeMessages={boardSync.subscribeMessages}
            subscribeTurnUpdates={boardSync.subscribeTurnUpdates}
            subscribeBoardUpdates={boardSync.subscribeBoardUpdates}
            onAcked={boardSync.applyChannelAck}
            onOpenReceipt={(id) => {
              setInspectedTurnId(null);
              setInspectedReceiptId(id);
            }}
            onOpenTurn={(id) => {
              setInspectedReceiptId(null);
              setInspectedTurnId(id);
            }}
          />
        )}
      </main>

      {inspectedTurnId && (
        <TurnInspector
          turnId={inspectedTurnId}
          onClose={() => setInspectedTurnId(null)}
        />
      )}

      {inspectedReceiptId && (
        <ReceiptInspector
          receiptId={inspectedReceiptId}
          onClose={() => setInspectedReceiptId(null)}
        />
      )}
    </div>
  );
}
