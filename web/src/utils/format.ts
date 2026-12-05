import type { Build, BuildTelemetry, OverviewResponse } from "../api/types";

export type VerifyBadgeState = "verified" | "stale" | "failed" | "dirty" | "none";

/**
 * Strict Verify badge semantics:
 * Green `verified` ONLY when `verify_status === "passed"` AND both `verify_sha`
 * and `head_sha` are present and identical.
 */
export function verifyBadgeState(
  build: Pick<Build, "verify_status" | "verify_sha" | "head_sha">,
): VerifyBadgeState {
  const status = build.verify_status;
  if (status === "passed") {
    if (
      build.verify_sha !== null &&
      build.verify_sha.length > 0 &&
      build.head_sha !== null &&
      build.head_sha.length > 0 &&
      build.verify_sha === build.head_sha
    ) {
      return "verified";
    }
    return "stale";
  }
  if (status === "stale") {
    return "stale";
  }
  if (status === "failed") {
    return "failed";
  }
  if (status === "dirty") {
    return "dirty";
  }
  return "none";
}

export function verifyBadgeLabel(state: VerifyBadgeState): string {
  switch (state) {
    case "verified":
      return "Verified";
    case "stale":
      return "Stale";
    case "failed":
      return "Failed";
    case "dirty":
      return "Dirty";
    case "none":
      return "Unverified";
  }
}

export function getBuildTelemetry(
  overview: Pick<OverviewResponse, "build_telemetry"> | null | undefined,
  buildId: string,
): BuildTelemetry {
  const entry = overview?.build_telemetry?.[buildId];
  if (entry) {
    return entry;
  }
  return {
    turn_count: 0,
    total_duration_ms: 0,
    input_tokens: null,
    output_tokens: null,
    cached_tokens: null,
    total_tokens: null,
  };
}

export function shortSha(sha: string | null | undefined, len = 7): string {
  if (!sha) {
    return "—";
  }
  return sha.slice(0, len);
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) {
    return "—";
  }
  if (ms < 1000) {
    return `${Math.round(ms)}ms`;
  }
  const totalSec = Math.floor(ms / 1000);
  if (totalSec < 60) {
    return `${totalSec}s`;
  }
  const minutes = Math.floor(totalSec / 60);
  const seconds = totalSec % 60;
  if (minutes < 60) {
    return seconds === 0 ? `${minutes}m` : `${minutes}m ${seconds}s`;
  }
  const hours = Math.floor(minutes / 60);
  const remMinutes = minutes % 60;
  return remMinutes === 0 ? `${hours}h` : `${hours}h ${remMinutes}m`;
}

export function formatElapsedSince(startedAt: string, nowMs: number): string {
  const parsed = Date.parse(startedAt);
  if (!Number.isFinite(parsed)) {
    return "0s";
  }
  const diff = Math.max(0, nowMs - parsed);
  return formatDuration(diff < 1000 ? 1000 : diff);
}

export function formatTokens(count: number | null | undefined): string {
  if (count === null || count === undefined || !Number.isFinite(count)) {
    return "—";
  }
  const abs = Math.abs(count);
  if (abs >= 1_000_000) {
    return `${(count / 1_000_000).toFixed(2).replace(/\.?0+$/, "")}M`;
  }
  if (abs >= 10_000) {
    return `${(count / 1_000).toFixed(1).replace(/\.0$/, "")}k`;
  }
  if (abs >= 1_000) {
    return `${(count / 1_000).toFixed(1).replace(/\.0$/, "")}k`;
  }
  return String(Math.round(count));
}

export function formatRelativeTime(iso: string, nowMs = Date.now()): string {
  const parsed = Date.parse(iso);
  if (!Number.isFinite(parsed)) {
    return iso;
  }
  const diffSec = Math.round((nowMs - parsed) / 1000);
  if (diffSec < 5) {
    return "just now";
  }
  if (diffSec < 60) {
    return `${diffSec}s ago`;
  }
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) {
    return `${diffMin}m ago`;
  }
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) {
    return `${diffHr}h ago`;
  }
  const diffDay = Math.floor(diffHr / 24);
  if (diffDay < 14) {
    return `${diffDay}d ago`;
  }
  return new Date(parsed).toLocaleDateString();
}

export function formatTimestamp(iso: string): string {
  const parsed = Date.parse(iso);
  if (!Number.isFinite(parsed)) {
    return iso;
  }
  const d = new Date(parsed);
  return d.toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export interface ActorBadgeInfo {
  label: string;
  role: string;
  tone: "user" | "director" | "lead" | "specialist" | "system";
}

export function actorRoleBadge(actor: string): ActorBadgeInfo {
  if (actor === "user") {
    return { label: "user", role: "user", tone: "user" };
  }
  if (actor === "director") {
    return { label: "director", role: "director", tone: "director" };
  }
  if (actor === "system") {
    return { label: "system", role: "system", tone: "system" };
  }
  const colonIdx = actor.indexOf(":");
  const role = colonIdx > 0 ? actor.slice(0, colonIdx) : actor;
  if (role === "lead") {
    return { label: actor, role: "lead", tone: "lead" };
  }
  return { label: actor, role, tone: "specialist" };
}

export function shortActorLabel(actor: string): string {
  const colonIdx = actor.indexOf(":");
  return colonIdx > 0 ? actor.slice(0, colonIdx) : actor;
}

/**
 * Compact PR badge text (`#42 · open`), `PR · open` for a URL-only link (custom forge without a
 * recognizable number), or `null` when no PR is linked.
 */
export function formatPrBadge(build: {
  pr_number?: number | null;
  pr_url?: string | null;
  pr_state?: string | null;
}): string | null {
  const state = build.pr_state ?? "linked";
  if (build.pr_number != null) return `#${build.pr_number} · ${state}`;
  if (build.pr_url && build.pr_url.trim() !== "") return `PR · ${state}`;
  return null;
}

/** The PR URL when it is safe to render as a link (`http:`/`https:` only), else `null`. */
export function safePrUrl(url: string | null | undefined): string | null {
  if (!url) return null;
  try {
    const parsed = new URL(url);
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? url : null;
  } catch {
    return null;
  }
}
