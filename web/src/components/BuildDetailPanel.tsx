import { useCallback, useEffect, useRef, useState } from "react";
import {
  CheckCircle2,
  Clock,
  Cpu,
  FileCheck2,
  GitBranch,
  Play,
  Radio,
  ShieldAlert,
  ShieldQuestion,
  Terminal,
  X,
  XCircle,
} from "lucide-react";
import { fetchBuildDetail, isAbortError } from "../api/client";
import type { BuildDetailResponse } from "../api/types";
import type {
  BoardUpdateListener,
  TurnUpdateListener,
} from "../hooks/useBoardSync";
import {
  formatDuration,
  formatElapsedSince,
  formatPrBadge,
  formatRelativeTime,
  formatTokens,
  shortActorLabel,
  shortSha,
  verifyBadgeLabel,
  verifyBadgeState,
  safePrUrl,
} from "../utils/format";

export interface BuildDetailPanelProps {
  slug: string;
  openSeq: number;
  nowMs: number;
  subscribeBoardUpdates: (listener: BoardUpdateListener) => () => void;
  subscribeTurnUpdates: (listener: TurnUpdateListener) => () => void;
  onClose: () => void;
  onOpenReceipt: (receiptId: string) => void;
  onOpenTurn: (turnId: string) => void;
}

const RELEVANT_REASONS = new Set([
  "builds",
  "tickets",
  "jobs",
  "receipts",
  "turns",
  "channels",
]);

export function BuildDetailPanel({
  slug,
  openSeq,
  nowMs,
  subscribeBoardUpdates,
  subscribeTurnUpdates,
  onClose,
  onOpenReceipt,
  onOpenTurn,
}: BuildDetailPanelProps) {
  const [detail, setDetail] = useState<BuildDetailResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [activeTab, setActiveTab] = useState<"overview" | "runs" | "receipts">(
    "overview",
  );

  const reqIdRef = useRef(0);
  const abortRef = useRef<AbortController | null>(null);
  const buildIdRef = useRef<string | null>(null);
  buildIdRef.current = detail?.build.id ?? null;

  const loadDetail = useCallback(
    (showSpinner: boolean) => {
      abortRef.current?.abort();
      const controller = new AbortController();
      abortRef.current = controller;
      const reqId = ++reqIdRef.current;

      if (showSpinner) {
        setLoading(true);
      }

      fetchBuildDetail(slug, controller.signal)
        .then((data) => {
          if (reqId !== reqIdRef.current || controller.signal.aborted) {
            return;
          }
          setDetail(data);
          setLoading(false);
          setError(null);
        })
        .catch((err) => {
          if (reqId !== reqIdRef.current || isAbortError(err)) {
            return;
          }
          setLoading(false);
          setError(
            err instanceof Error ? err.message : "Failed to load build details",
          );
        });
    },
    [slug],
  );

  useEffect(() => {
    setDetail(null);
    setError(null);
    loadDetail(true);
    return () => {
      abortRef.current?.abort();
    };
  }, [slug, loadDetail]);

  // Refresh on SSE open / reconnect.
  const lastOpenSeqRef = useRef(openSeq);
  useEffect(() => {
    if (openSeq === lastOpenSeqRef.current) {
      return;
    }
    lastOpenSeqRef.current = openSeq;
    loadDetail(false);
  }, [openSeq, loadDetail]);

  useEffect(() => {
    return subscribeBoardUpdates((ev) => {
      if (ev.reasons.some((r) => RELEVANT_REASONS.has(r))) {
        loadDetail(false);
      }
    });
  }, [subscribeBoardUpdates, loadDetail]);

  useEffect(() => {
    return subscribeTurnUpdates((run) => {
      if (run.build_id && run.build_id === buildIdRef.current) {
        setDetail((prev) => {
          if (!prev) {
            return prev;
          }
          const others = prev.turn_runs.filter((r) => r.id !== run.id);
          return {
            ...prev,
            turn_runs: [run, ...others].sort((a, b) =>
              b.started_at.localeCompare(a.started_at),
            ),
          };
        });
      }
    });
  }, [subscribeTurnUpdates]);

  const build = detail?.build;
  const verifyState = build ? verifyBadgeState(build) : "none";
  const VerifyIcon =
    verifyState === "verified"
      ? CheckCircle2
      : verifyState === "failed"
        ? XCircle
        : verifyState === "stale" || verifyState === "dirty"
          ? ShieldAlert
          : ShieldQuestion;

  return (
    <aside
      className="detail-panel"
      aria-label={`Build details for ${slug}`}
      data-testid="build-detail-panel"
    >
      <div className="detail-panel__header">
        <div className="detail-panel__title">
          <span className="mono">{slug}</span>
          {build && (
            <span className={`pill pill--status pill--status-${build.status}`}>
              {build.status}
            </span>
          )}
        </div>
        <button
          type="button"
          className="icon-btn"
          onClick={onClose}
          aria-label="Close build details"
        >
          <X size={15} />
        </button>
      </div>

      <div className="detail-panel__tabs" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "overview"}
          className={`tab-btn${activeTab === "overview" ? " tab-btn--active" : ""}`}
          onClick={() => setActiveTab("overview")}
        >
          Details
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "runs"}
          className={`tab-btn${activeTab === "runs" ? " tab-btn--active" : ""}`}
          onClick={() => setActiveTab("runs")}
        >
          Runs ({detail?.turn_runs.length ?? 0})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "receipts"}
          className={`tab-btn${activeTab === "receipts" ? " tab-btn--active" : ""}`}
          onClick={() => setActiveTab("receipts")}
        >
          Receipts ({detail?.verify_receipts.length ?? 0})
        </button>
      </div>

      <div className="detail-panel__body">
        {loading && !detail ? (
          <div className="empty-state empty-state--compact">
            Loading build details...
          </div>
        ) : error && !detail ? (
          <div className="error-banner">{error}</div>
        ) : !detail || !build ? null : activeTab === "overview" ? (
          <div className="detail-section-stack">
            <div className="detail-kv-list">
              <div className="detail-kv">
                <span className="detail-kv__label">Stage</span>
                <span className="pill pill--stage">{build.stage}</span>
              </div>
              {detail.ticket && (
                <div className="detail-kv">
                  <span className="detail-kv__label">Ticket</span>
                  <span className="detail-kv__value">
                    <span className="mono">{detail.ticket.id}</span> ·{" "}
                    {detail.ticket.title}
                  </span>
                </div>
              )}
              <div className="detail-kv">
                <span className="detail-kv__label">Branch</span>
                <span className="detail-kv__value mono">
                  <GitBranch size={12} /> {build.branch} → {build.target_branch}
                </span>
              </div>
              {formatPrBadge(build) && (
                <div className="detail-kv">
                  <span className="detail-kv__label">PR</span>
                  <span className="detail-kv__value mono">
                    {safePrUrl(build.pr_url) ? (
                      <a
                        href={safePrUrl(build.pr_url) ?? undefined}
                        target="_blank"
                        rel="noopener noreferrer"
                      >
                        {formatPrBadge(build)}
                      </a>
                    ) : (
                      formatPrBadge(build)
                    )}
                  </span>
                </div>
              )}
              <div className="detail-kv">
                <span className="detail-kv__label">HEAD</span>
                <span className="detail-kv__value mono">
                  {shortSha(build.head_sha, 12)}
                </span>
              </div>
              <div className="detail-kv">
                <span className="detail-kv__label">Verify</span>
                {build.verify_receipt_id ? (
                  <button
                    type="button"
                    className={`verify-badge verify-badge--${verifyState}`}
                    onClick={() => onOpenReceipt(build.verify_receipt_id!)}
                    data-verify-state={verifyState}
                  >
                    <VerifyIcon size={12} />
                    <span>{verifyBadgeLabel(verifyState)}</span>
                    {build.verify_sha && (
                      <span className="mono">{shortSha(build.verify_sha)}</span>
                    )}
                  </button>
                ) : (
                  <span
                    className={`verify-badge verify-badge--${verifyState} verify-badge--static`}
                    data-verify-state={verifyState}
                  >
                    <VerifyIcon size={12} />
                    <span>{verifyBadgeLabel(verifyState)}</span>
                  </span>
                )}
              </div>
              <div className="detail-kv">
                <span className="detail-kv__label">Budget</span>
                <span className="detail-kv__value mono">
                  {build.turns_used}/{build.turns_budget} turns
                </span>
              </div>
            </div>

            {build.summary && (
              <div className="detail-box">
                <div className="detail-box__label">Summary</div>
                <p className="detail-box__text">{build.summary}</p>
              </div>
            )}

            {build.blocked_reason && (
              <div className="build-card__blocked">
                <span>Blocked: {build.blocked_reason}</span>
              </div>
            )}

            {detail.specialist_jobs.length > 0 && (
              <div className="detail-box">
                <div className="detail-box__label">
                  Specialist Jobs ({detail.specialist_jobs.length})
                </div>
                <div className="mini-list">
                  {detail.specialist_jobs.slice(0, 10).map((job) => (
                    <div key={job.id} className="mini-row">
                      <span className="mono">{job.role}</span>
                      <span
                        className={`pill pill--job pill--job-${job.status}`}
                      >
                        {job.status}
                      </span>
                    </div>
                  ))}
                </div>
              </div>
            )}
          </div>
        ) : activeTab === "runs" ? (
          detail.turn_runs.length === 0 ? (
            <div className="empty-state empty-state--compact">
              No turn runs recorded for this build yet.
            </div>
          ) : (
            <div className="detail-list">
              {detail.turn_runs.map((run) => {
                const isLive = run.ended_at === null;
                return (
                  <button
                    key={run.id}
                    type="button"
                    className={`detail-item${
                      isLive ? " detail-item--live" : ""
                    }`}
                    onClick={() => onOpenTurn(run.id)}
                  >
                    <div className="detail-item__top">
                      <span className="detail-item__actor">
                        {isLive ? (
                          <Radio size={12} className="live-agent-pill__icon" />
                        ) : (
                          <Terminal size={12} />
                        )}
                        <span>{shortActorLabel(run.actor)}</span>
                      </span>
                      <span className="mono detail-item__meta">
                        {isLive
                          ? formatElapsedSince(run.started_at, nowMs)
                          : formatDuration(run.duration_ms)}
                      </span>
                    </div>
                    <div className="detail-item__sub">
                      <span className="mono">
                        {run.runner}
                        {run.model ? ` · ${run.model}` : ""}
                        {run.override_scope
                          ? ` · override: ${run.override_scope}`
                          : ""}
                      </span>
                      <span className="mono">
                        {run.total_tokens !== null ? (
                          <>
                            <Cpu size={11} /> {formatTokens(run.total_tokens)}
                          </>
                        ) : isLive ? (
                          "running"
                        ) : (
                          `exit ${run.exit_code ?? "?"}`
                        )}
                      </span>
                    </div>
                  </button>
                );
              })}
            </div>
          )
        ) : detail.verify_receipts.length === 0 ? (
          <div className="empty-state empty-state--compact">
            No verify receipts recorded yet.
          </div>
        ) : (
          <div className="detail-list">
            {detail.verify_receipts.map((rec) => {
              const isCurrent =
                rec.passed &&
                rec.clean &&
                build.head_sha !== null &&
                rec.commit_sha === build.head_sha;
              return (
                <button
                  key={rec.id}
                  type="button"
                  className="detail-item"
                  onClick={() => onOpenReceipt(rec.id)}
                >
                  <div className="detail-item__top">
                    <span className="detail-item__actor mono">
                      <FileCheck2 size={12} />
                      {rec.id}
                    </span>
                    <span
                      className={`pill ${
                        rec.passed && rec.clean
                          ? isCurrent
                            ? "pill--emerald"
                            : "pill--amber"
                          : "pill--rose"
                      }`}
                    >
                      {rec.passed
                        ? rec.clean
                          ? isCurrent
                            ? "current"
                            : "passed"
                          : "dirty"
                        : "failed"}
                    </span>
                  </div>
                  <div className="detail-item__sub">
                    <span className="mono">{shortSha(rec.commit_sha, 10)}</span>
                    <span>
                      <Clock size={11} /> {formatRelativeTime(rec.created_at)}
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        )}
      </div>

      {detail && detail.turn_runs.length > 0 && activeTab === "overview" && (
        <div className="detail-panel__footer">
          <button
            type="button"
            className="btn btn--ghost btn--sm btn--full"
            onClick={() => onOpenTurn(detail.turn_runs[0].id)}
          >
            <Play size={12} />
            <span>
              Inspect latest turn ({shortActorLabel(detail.turn_runs[0].actor)})
            </span>
          </button>
        </div>
      )}
    </aside>
  );
}
