import { describe, expect, it } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { Ticket } from "../api/types";
import { TicketsPanel, sanitizeExternalUrl } from "../components/TicketsPanel";

function makeTicket(overrides: Partial<Ticket> = {}): Ticket {
  return {
    id: "T-1",
    title: "Default ticket",
    body: "",
    status: "ready",
    target_branch: "main-v2",
    labels: [],
    priority: "normal",
    assignees: [],
    blocked_by: [],
    blockers_resolved: true,
    unresolved_blockers: [],
    kind: "work",
    parent_id: null,
    external_url: null,
    source: "local",
    created_at: "2026-12-01T00:00:00Z",
    updated_at: "2026-12-01T00:00:00Z",
    ...overrides,
  };
}

describe("TicketsPanel", () => {
  it("excludes icebox, done, and closed tickets from the open count and toggles icebox/done visibility", () => {
    const tickets: Ticket[] = [
      makeTicket({ id: "T-1", title: "Active item", status: "in_progress" }),
      makeTicket({ id: "T-2", title: "Ready item", status: "ready" }),
      makeTicket({ id: "T-3", title: "Parked idea", status: "icebox" }),
      makeTicket({ id: "T-4", title: "Shipped item", status: "done" }),
      makeTicket({ id: "T-5", title: "Cancelled item", status: "closed" }),
    ];

    const { container } = render(<TicketsPanel tickets={tickets} />);

    expect(screen.getByText("2 open")).toBeTruthy();
    expect(screen.getByText("1 icebox")).toBeTruthy();

    // Icebox is visible by default with distinct muted row + dashed pill styling.
    expect(screen.getByText("Parked idea")).toBeTruthy();
    const iceboxRow = container.querySelector(".ticket-row--icebox");
    expect(iceboxRow).not.toBeNull();
    expect(iceboxRow?.querySelector(".pill--ticket-icebox")).not.toBeNull();

    // Done & closed are hidden by default.
    expect(screen.queryByText("Shipped item")).toBeNull();
    expect(screen.queryByText("Cancelled item")).toBeNull();

    // Unchecking "Show icebox" hides icebox tickets.
    const showIceboxCheckbox = screen.getByLabelText("Show icebox");
    fireEvent.click(showIceboxCheckbox);
    expect(screen.queryByText("Parked idea")).toBeNull();

    // Checking "Show done" reveals done and closed tickets.
    const showDoneCheckbox = screen.getByLabelText("Show done");
    fireEvent.click(showDoneCheckbox);
    expect(screen.getByText("Shipped item")).toBeTruthy();
    expect(screen.getByText("Cancelled item")).toBeTruthy();
  });

  it("renders priority badges, node kind, parent_id, labels, assignees, and blocker states", () => {
    const tickets: Ticket[] = [
      makeTicket({
        id: "T-10",
        title: "Integration node",
        kind: "node",
        priority: "urgent",
        labels: ["epic", "backend"],
        assignees: ["alice"],
      }),
      makeTicket({
        id: "T-11",
        title: "Blocked child",
        priority: "high",
        parent_id: "T-10",
        blocked_by: ["T-1", "T-2"],
        blockers_resolved: false,
        unresolved_blockers: ["T-1", "T-2"],
      }),
      makeTicket({
        id: "T-12",
        title: "Unblocked normal task",
        priority: "normal",
        blocked_by: ["T-1"],
        blockers_resolved: true,
        unresolved_blockers: [],
      }),
      makeTicket({
        id: "T-13",
        title: "Low priority polish",
        priority: "low",
      }),
    ];

    const { container } = render(<TicketsPanel tickets={tickets} />);

    expect(container.querySelector(".pill--ticket-node")?.textContent).toBe("node");
    expect(container.querySelector(".pill--priority-urgent")?.textContent).toBe("urgent");
    expect(container.querySelector(".pill--priority-high")?.textContent).toBe("high");
    expect(container.querySelector(".pill--priority-low")?.textContent).toBe("low");
    // Normal priority is omitted from summary badges.
    expect(container.querySelector(".pill--priority-normal")).toBeNull();

    expect(screen.getByText("epic")).toBeTruthy();
    expect(screen.getByText("backend")).toBeTruthy();
    expect(screen.getByText("@alice")).toBeTruthy();
    expect(screen.getByText("↳ T-10")).toBeTruthy();

    const blockedPill = container.querySelector(".pill--ticket-blocked");
    expect(blockedPill?.textContent).toContain("Blocked (2)");
    expect(blockedPill?.getAttribute("title")).toBe("Blocked by: T-1, T-2");

    const unblockedPill = container.querySelector(".pill--ticket-unblocked");
    expect(unblockedPill?.textContent).toContain("Unblocked");

    // Expanding a metadata-only ticket (empty body) reveals its priority and blockers.
    fireEvent.click(screen.getByText("Unblocked normal task"));
    expect(container.querySelector(".ticket-row__meta")?.textContent).toContain("normal");
    expect(container.querySelector(".ticket-row__meta")?.textContent).toContain("resolved");
  });

  it("validates external_url protocols strictly and renders safe links outside the expand button", () => {
    expect(sanitizeExternalUrl("https://github.com/org/repo/issues/42")).toBe(
      "https://github.com/org/repo/issues/42",
    );
    expect(sanitizeExternalUrl("http://localhost:8080/issues/1")).toBe(
      "http://localhost:8080/issues/1",
    );
    expect(sanitizeExternalUrl("javascript:alert(1)")).toBeNull();
    expect(sanitizeExternalUrl("JAVASCRIPT:alert(1)")).toBeNull();
    expect(sanitizeExternalUrl("data:text/html,<script>alert(1)</script>")).toBeNull();
    expect(sanitizeExternalUrl("  ")).toBeNull();
    expect(sanitizeExternalUrl(null)).toBeNull();

    const tickets: Ticket[] = [
      makeTicket({
        id: "#42",
        title: "GitHub issue",
        source: "github",
        external_url: "https://github.com/org/repo/issues/42",
      }),
      makeTicket({
        id: "#43",
        title: "Malicious URL issue",
        source: "command",
        external_url: "javascript:alert(1)",
      }),
    ];

    const { container } = render(<TicketsPanel tickets={tickets} />);
    const anchors = Array.from(container.querySelectorAll("a.ticket-row__ext-link"));
    expect(anchors).toHaveLength(1);
    expect(anchors[0].getAttribute("href")).toBe(
      "https://github.com/org/repo/issues/42",
    );
    expect(anchors[0].getAttribute("target")).toBe("_blank");
    expect(anchors[0].getAttribute("rel")).toBe("noopener noreferrer");
    // Must not be nested inside a <button>.
    expect(anchors[0].closest("button")).toBeNull();
    expect(container.querySelector('a[href^="javascript:"]')).toBeNull();
  });
});
