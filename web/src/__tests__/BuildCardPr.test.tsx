import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import type { Build, BuildTelemetry } from "../api/types";
import { BuildCard } from "../components/BuildCard";

function makeBuild(overrides: Partial<Build> = {}): Build {
  return {
    id: "bld_1",
    slug: "feat",
    ticket_id: null,
    target_branch: "main",
    branch: "ab/feat",
    worktree_path: "/tmp/feat",
    status: "active",
    stage: "coding",
    summary: "",
    head_sha: null,
    verify_receipt_id: null,
    verify_sha: null,
    verify_status: "none",
    blocked_reason: null,
    turns_used: 1,
    turns_budget: 20,
    merge_approved_by: null,
    merge_approved_sha: null,
    merge_approved_at: null,
    created_at: "2026-12-01T00:00:00Z",
    updated_at: "2026-12-01T00:00:00Z",
    ...overrides,
  };
}

const TELEMETRY: BuildTelemetry = {
  turn_count: 0,
  total_duration_ms: 0,
  input_tokens: null,
  output_tokens: null,
  cached_tokens: null,
  total_tokens: null,
};

function renderCard(build: Build) {
  const noop = () => {};
  return render(
    <BuildCard
      build={build}
      telemetry={TELEMETRY}
      activeRuns={[]}
      nowMs={Date.parse("2026-12-01T00:10:00Z")}
      unreadCount={0}
      onSelectBuild={noop}
      onOpenReceipt={noop}
      onOpenTurn={noop}
    />,
  );
}

describe("BuildCard PR badge", () => {
  it("renders a numbered PR badge", () => {
    renderCard(makeBuild({ pr_number: 42, pr_state: "open", pr_url: "https://x/pull/42" }));
    expect(screen.getByTestId("pr-badge-feat").textContent).toBe("#42 · open");
  });

  it("renders a fallback badge for a URL-only PR link", () => {
    renderCard(
      makeBuild({ pr_number: null, pr_state: "open", pr_url: "https://forge.example/r/abc" }),
    );
    expect(screen.getByTestId("pr-badge-feat").textContent).toBe("PR · open");
  });

  it("renders no badge without a PR link", () => {
    renderCard(makeBuild());
    expect(screen.queryByTestId("pr-badge-feat")).toBeNull();
  });
});
