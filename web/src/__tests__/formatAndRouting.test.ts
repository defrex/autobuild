import { describe, expect, it } from "vitest";
import {
  formatDuration,
  formatTokens,
  getBuildTelemetry,
  verifyBadgeState,
} from "../utils/format";
import {
  buildSlugFromChannelId,
  parseRoute,
  routeToPath,
} from "../utils/routing";

describe("format utilities", () => {
  it("enforces strict Verify badge semantics (green only when passed and verify_sha == head_sha)", () => {
    expect(
      verifyBadgeState({
        verify_status: "passed",
        verify_sha: "abc123",
        head_sha: "abc123",
      }),
    ).toBe("verified");

    // Passed on older commit -> stale, NEVER verified
    expect(
      verifyBadgeState({
        verify_status: "passed",
        verify_sha: "abc123",
        head_sha: "def456",
      }),
    ).toBe("stale");

    // Passed with missing head_sha -> stale
    expect(
      verifyBadgeState({
        verify_status: "passed",
        verify_sha: "abc123",
        head_sha: null,
      }),
    ).toBe("stale");

    expect(
      verifyBadgeState({
        verify_status: "failed",
        verify_sha: "abc123",
        head_sha: "abc123",
      }),
    ).toBe("failed");

    expect(
      verifyBadgeState({
        verify_status: "dirty",
        verify_sha: "abc123",
        head_sha: "abc123",
      }),
    ).toBe("dirty");

    expect(
      verifyBadgeState({
        verify_status: "none",
        verify_sha: null,
        head_sha: "abc123",
      }),
    ).toBe("none");
  });

  it("formats durations, tokens (including null), and empty build_telemetry defaults", () => {
    expect(formatDuration(null)).toBe("—");
    expect(formatDuration(450)).toBe("450ms");
    expect(formatDuration(34_000)).toBe("34s");
    expect(formatDuration(80_000)).toBe("1m 20s");
    expect(formatDuration(3_660_000)).toBe("1h 1m");

    expect(formatTokens(null)).toBe("—");
    expect(formatTokens(undefined)).toBe("—");
    expect(formatTokens(850)).toBe("850");
    expect(formatTokens(12_400)).toBe("12.4k");
    expect(formatTokens(1_250_000)).toBe("1.25M");

    expect(getBuildTelemetry({ build_telemetry: {} }, "bld_missing")).toEqual({
      turn_count: 0,
      total_duration_ms: 0,
      input_tokens: null,
      output_tokens: null,
      cached_tokens: null,
      total_tokens: null,
    });
  });
});

describe("routing utilities", () => {
  it("parses and serializes overview, channel, and dotted build slugs cleanly", () => {
    expect(parseRoute("/")).toEqual({ view: "overview" });
    expect(routeToPath({ view: "overview" })).toBe("/");

    const dotted = parseRoute("/builds/v2.0");
    expect(dotted).toEqual({
      view: "channel",
      channelId: "build-v2.0",
      buildSlug: "v2.0",
      openBuildPanel: true,
    });
    expect(routeToPath(dotted)).toBe("/builds/v2.0");

    const ch = parseRoute("/channels/build-v2.0");
    expect(ch).toEqual({
      view: "channel",
      channelId: "build-v2.0",
      buildSlug: "v2.0",
      openBuildPanel: false,
    });
    expect(routeToPath(ch)).toBe("/channels/build-v2.0");

    expect(buildSlugFromChannelId("build-web-ui-spa")).toBe("web-ui-spa");
    expect(buildSlugFromChannelId("general")).toBeNull();
  });
});

describe("PR badge utilities", () => {
  it("formats the linked PR badge and hides it when unlinked", async () => {
    const { formatPrBadge } = await import("../utils/format");
    expect(formatPrBadge({ pr_number: 42, pr_state: "open" })).toBe("#42 · open");
    expect(formatPrBadge({ pr_number: 7, pr_state: null })).toBe("#7 · linked");
    expect(formatPrBadge({ pr_number: null, pr_state: "open" })).toBeNull();
    expect(formatPrBadge({})).toBeNull();
    expect(
      formatPrBadge({ pr_url: "https://forge.example/reviews/abc", pr_state: "open" }),
    ).toBe("PR · open");
    expect(formatPrBadge({ pr_url: "https://forge.example/reviews/abc" })).toBe(
      "PR · linked",
    );
    expect(formatPrBadge({ pr_url: "  " })).toBeNull();
  });

  it("only links http(s) PR URLs", async () => {
    const { safePrUrl } = await import("../utils/format");
    expect(safePrUrl("https://github.com/o/r/pull/42")).toBe(
      "https://github.com/o/r/pull/42",
    );
    expect(safePrUrl("http://forge.local/pr/1")).toBe("http://forge.local/pr/1");
    expect(safePrUrl("javascript:alert(1)")).toBeNull();
    expect(safePrUrl("data:text/html,x")).toBeNull();
    expect(safePrUrl("not a url")).toBeNull();
    expect(safePrUrl(null)).toBeNull();
  });
});
