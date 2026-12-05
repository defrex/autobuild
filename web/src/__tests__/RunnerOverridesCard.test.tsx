import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import type { RunnerOverride } from "../api/types";
import {
  RunnerOverridesCard,
  describeOverrideExpiry,
} from "../components/RunnerOverridesCard";

const NOW = Date.parse("2026-12-01T00:00:00Z");

function makeOverride(overrides: Partial<RunnerOverride> = {}): RunnerOverride {
  return {
    scope: "coder",
    runner: "codex",
    model: null,
    args: [],
    expires_at: "2026-12-01T00:42:00Z",
    set_by: "director",
    reason: "quota",
    created_at: "2026-12-01T00:00:00Z",
    source_turn_id: null,
    activated_at: "2026-12-01T00:00:00Z",
    pending_ttl_seconds: null,
    ...overrides,
  };
}

describe("RunnerOverridesCard", () => {
  it("is hidden when there are no overrides and no hold", () => {
    const { container } = render(
      <RunnerOverridesCard overrides={[]} hold={null} nowMs={NOW} />,
    );
    expect(container.innerHTML).toBe("");
  });

  it("renders active and pending overrides plus the fallback hold", () => {
    const pending = makeOverride({
      scope: "director",
      set_by: "system",
      expires_at: null,
      activated_at: null,
      pending_ttl_seconds: 1800,
      source_turn_id: "trn_primary",
    });
    render(
      <RunnerOverridesCard
        overrides={[makeOverride(), pending]}
        hold={{ until: "2026-12-01T00:30:00Z", timer_id: "tmr_1" }}
        nowMs={NOW}
      />,
    );
    expect(screen.getByTestId("runner-override-coder").textContent).toContain(
      "expires in 42m",
    );
    const dir = screen.getByTestId("runner-override-director").textContent ?? "";
    expect(dir).toContain("→ codex");
    expect(dir).toContain("system, pending — cooldown 30m starts at first fallback launch");
    expect(screen.getByTestId("director-fallback-hold").textContent).toContain(
      "(timer tmr_1)",
    );
  });

  it("describes expiry for unbounded and expired rows", () => {
    expect(describeOverrideExpiry(makeOverride({ expires_at: null }), NOW)).toBe(
      "no expiry",
    );
    expect(
      describeOverrideExpiry(
        makeOverride({ expires_at: "2026-11-30T00:00:00Z" }),
        NOW,
      ),
    ).toBe("expired");
  });
});
