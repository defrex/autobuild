import { Shuffle } from "lucide-react";
import type { DirectorFallbackHold, RunnerOverride } from "../api/types";
import { formatDuration, formatTimestamp } from "../utils/format";

export interface RunnerOverridesCardProps {
  overrides: RunnerOverride[];
  hold: DirectorFallbackHold | null | undefined;
  nowMs: number;
}

/** Expiry fragment for one override (pending failover rows have no clock yet). */
export function describeOverrideExpiry(o: RunnerOverride, nowMs: number): string {
  if (o.activated_at === null) {
    const ttl = formatDuration((o.pending_ttl_seconds ?? 0) * 1000);
    return `pending — cooldown ${ttl} starts at first fallback launch`;
  }
  if (!o.expires_at) {
    return "no expiry";
  }
  const left = Date.parse(o.expires_at) - nowMs;
  if (!Number.isFinite(left) || left <= 0) {
    return "expired";
  }
  return `expires in ${formatDuration(left)}`;
}

/** Overview card listing active runner overrides and any Director fallback hold. Hidden when empty. */
export function RunnerOverridesCard({ overrides, hold, nowMs }: RunnerOverridesCardProps) {
  if (overrides.length === 0 && !hold) {
    return null;
  }
  return (
    <section className="live-strip runner-overrides" aria-label="Runner overrides">
      <Shuffle size={14} className="live-strip__icon" />
      <span className="live-strip__label">Runner overrides:</span>
      <div className="live-strip__pills">
        {overrides.map((o) => (
          <span
            key={o.scope}
            className="live-agent-pill"
            data-testid={`runner-override-${o.scope}`}
            title={o.reason || undefined}
          >
            <span>{o.scope}</span>
            <span className="mono">
              → {o.runner}
              {o.model ? ` · ${o.model}` : ""}
            </span>
            <span>
              ({o.set_by}, {describeOverrideExpiry(o, nowMs)})
            </span>
          </span>
        ))}
        {hold && (
          <span className="live-agent-pill" data-testid="director-fallback-hold">
            Director fallback hold until {formatTimestamp(hold.until)}
            {hold.timer_id ? ` (timer ${hold.timer_id})` : ""}
          </span>
        )}
      </div>
    </section>
  );
}
