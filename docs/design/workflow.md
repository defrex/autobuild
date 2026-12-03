# Design: Workflow, Skills & Merge Coordination

In Autobuild 2.0, the software development lifecycle is expressed as **written skills (SOPs)** executed by distinct roles communicating over the Board — not a hardcoded state machine.

---

## 1. Standard Build Lifecycle (SOP Default)

While a Build Lead can adapt to unusual situations, the default SOP for a standard feature or bugfix ticket follows a clear sequence with explicit quality gates:

```text
Ticket Ready / User Request
        │
        ▼
   [Director]  ── creates Build (worktree + #build-<slug> + record) ──▶ wakes Build Lead
        │
        ▼
  [Build Lead] (reactive, owns #build-<slug>)
    1. Plan        ──▶ spawns `planner` ⇄ `plan-reviewer` until plan approved
    2. Code        ──▶ spawns `coder` (codes, tests, runs `ab verify` → Receipt)
    3. Code Review ──▶ spawns `code-reviewer` (reviews diff + Verify Receipt)
                       └─ if findings: routes back to `coder`
    4. Acceptance  ──▶ spawns `tester` (first-class end-to-end acceptance testing)
                       └─ if failures: routes back to `coder`
    5. Merge Req   ──▶ posts ready-to-merge in `#merges` (@director)
        │
        ▼
   [Director]  ── coordinates landing order in `#merges`
                  • approves immediately when clear, OR
                  • sequences / holds sibling builds to prevent merge thrash,
                    asking a Build Lead to rebase + re-verify before landing
        │
        ▼
  [Deterministic Merge] ── verifies Receipt matches HEAD + Director approval → merges
```

---

## 2. Acceptance Testing as a First-Class Role

In Autobuild 1.x, acceptance/UI verification lived as optional `verify:*` hooks tacked onto the end of a build. In 2.0, **Acceptance Testing (`tester`)** is promoted to a primary role alongside planning, coding, and code review:

- **Goal:** Verify the change from a user's or caller's perspective against the ticket's acceptance criteria — not just confirm that unit tests pass.
- **Independence:** Run by a fresh specialist (`tester`) separate from `coder` and `code-reviewer`.
- **Evidence:** Posts a concise acceptance report to `#build-<slug>` stating what was exercised (CLI commands, integration paths, UI/screenshots, failure scenarios) and linking any captured artifacts.
- **Adaptability:** For trivial docs-only or refactor tickets, the Build Lead's SOP defines when lightweight acceptance verification suffices (and records that rationale explicitly in `#build-<slug>`).

---

## 3. Merge Queue Coordination (Anti-Thrash Protocol)

Merge authority lives exclusively with the `director` (see [`decisions/003-director-merge-authority.md`](../decisions/003-director-merge-authority.md)):

- **Normal path:** A Build Lead posts a merge request in `#merges` with its branch, `HEAD` SHA, Verify Receipt ID, code review approval, and acceptance report. If the target branch has not conflicted and no fragile build is in flight, `director` authorizes the merge immediately.
- **Contention / thrash path:** Suppose Build A touches widely shared code and takes 15 minutes to verify, while Builds B, C, and D finish every 3 minutes.
  - The `director` observes Build A has already rebased once (or inspects its diff footprint / verify duration on its Build record).
  - The `director` posts in `#merges`: holding Builds B/C/D temporarily, instructing `lead:build-A` to rebase onto current target `HEAD` and run `ab verify`, and setting a safety Timer (e.g., 20 minutes) so the queue cannot stall indefinitely if Build A fails.
  - When Build A's fresh Verify Receipt arrives, `director` grants it the merge lease first, lands it, and then releases B/C/D.
- **Reconciliation:** When a rebase is required, the Build Lead spawns `reconciler` (or `coder`) to rebase/resolve conflicts and produce a fresh Verify Receipt (and re-run `code-reviewer`/`tester` if conflict resolution was non-trivial).

---

## 4. Handling Adaptations & Exceptions

When something unexpected happens (e.g., a broken external dependency on `main`, a flaky unrelated test blocking every build, or a ticket that turns out to be two tickets):
- Specialists escalate to their **Build Lead** in `#build-<slug>`.
- The **Build Lead** can adjust tactics locally (retry with different instructions, spawn a diagnostic helper, re-scope an implementation plan) or escalate to **`director`** in `#escalations`.
- The **Director** can coordinate across builds (e.g., pause new dispatches while a fix build lands for a broken `main`, or grant a temporary budget increase) and escalates to **`user`** whenever product intent, scope, or a safety-gate waiver is required.
- Any temporary policy waiver is recorded explicitly as a message/record on the Board so the audit trail shows *who* waived *what* and *why*.

---

## 5. Skills & Packaging

- Product default skills ship with Autobuild (`director`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`) and are installed/vendored into a consuming repository so teams can customize them for their own codebase.
- Repository-specific instructions (how to run the app for acceptance testing, local coding conventions, domain rules) stay in the consuming repository's own docs/skills — never hardcoded in Autobuild's product skills.

---

## 6. `[OPEN]` Design Questions

- **Ticket sources & intake:** Which ticket source ships first for v2? (Candidate: GitHub Issues + a minimal local file-based tracker, with a simple CLI/MCP adapter boundary for Linear/others later.)
- **Auto-dispatch vs. director-initiated dispatch:** Should `#intake` wake `director` automatically when a ticket is marked ready, or should initial v2 start builds strictly when `user` tells `director` to pick up a ticket (with automatic intake added as a toggle)?
- **Spec grooming skill:** Carry over a dedicated `spec` skill for human + Director ticket grooming before work is dispatched?
