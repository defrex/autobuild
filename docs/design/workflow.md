# Design: Workflow, Skills & Merge Coordination

In Autobuild 2.0, the software development lifecycle is expressed as **written skills (SOPs)** executed by distinct roles communicating over the Board — not a hardcoded state machine.

---

## 1. Interactive Director & Bootstrap Workflow

Before a dedicated chat UI exists, the user interacts with **Director** directly inside their native interactive coding CLI (`claude`, `codex`, `agy`):

1. Start the local supervisor daemon in one terminal: `ab up`.
2. Launch an interactive Director session in another terminal: `ab director` (or open your preferred CLI with `AB_ACTOR=director` and load the `director` skill).
3. Talk through what to build next, update `docs/` and commit to the target branch (`main-v2`), then have Director create local tickets (`ab ticket create ...`) and launch Builds (`ab build start <ticket_id>`).
4. Each Build runs autonomously in the background via its reactive **Build Lead** and **Specialists**, posting updates to `#build-<slug>`, merge requests to `#merges`, and problems to `#escalations`.
5. Director inspects progress on demand (`ab status`, `ab inbox`, `ab msg read #merges`) or watches live (`ab wait --for director`), resolves escalations, sequences merges to avoid thrash, and runs `ab merge approve <slug>`.

Once a chat UI is built (or when running unattended), switching `[director].mode = "reactive"` uses the exact same `director` skill and `ab` CLI commands automatically.

---

## 2. Standard Build Lifecycle (SOP Default)

While a Build Lead can adapt to unusual situations, the default SOP for a standard feature or bugfix ticket follows a clear sequence with explicit quality gates:

```text
Ticket Ready / User + Director Decision
        │
        ▼
   [Director]  ── `ab build start` (worktree + #build-<slug> + Build) ──▶ wakes Build Lead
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
                  • approves immediately when clear (`ab merge approve`), OR
                  • holds sibling builds to prevent merge thrash,
                    asking a Build Lead to rebase + re-verify before landing
        │
        ▼
  [Deterministic Merge] ── verifies Receipt matches HEAD + Director approval → merges
```

---

## 3. Acceptance Testing as a First-Class Role

In Autobuild 1.x, acceptance/UI verification lived as optional `verify:*` hooks tacked onto the end of a build. In 2.0, **Acceptance Testing (`tester`)** is promoted to a primary role alongside planning, coding, and code review:

- **Goal:** Verify the change from a user's or caller's perspective against the ticket's acceptance criteria — not just confirm that unit tests pass.
- **Independence:** Run by a fresh specialist (`tester`) separate from `coder` and `code-reviewer`.
- **Evidence:** Posts a concise acceptance report to `#build-<slug>` stating what was exercised (CLI commands, integration paths, UI/screenshots, failure scenarios) and linking any captured artifacts.
- **Adaptability:** For trivial docs-only or refactor tickets, the Build Lead's SOP defines when lightweight acceptance verification suffices (and records that rationale explicitly in `#build-<slug>`).

---

## 4. Merge Queue Coordination (Anti-Thrash Protocol)

Merge authority lives exclusively with the `director` (see [`decisions/003-director-merge-authority.md`](../decisions/003-director-merge-authority.md)):

- **Normal path:** A Build Lead posts a merge request in `#merges` with its branch, `HEAD` SHA, Verify Receipt ID, code review approval, and acceptance report. If the target branch has not conflicted and no fragile build is in flight, `director` runs `ab merge approve <slug>` immediately.
- **Contention / thrash path:** Suppose Build A touches widely shared code and takes 15 minutes to verify, while Builds B, C, and D finish every 3 minutes.
  - The `director` observes Build A has already rebased once (or inspects its diff footprint / verify duration on its Build record).
  - The `director` posts in `#merges`: holding Builds B/C/D temporarily, instructing `lead:build-A` to rebase onto current target `HEAD` and run `ab verify`, and setting a safety Timer (e.g., 20 minutes) so the queue cannot stall indefinitely if Build A fails.
  - When Build A's fresh Verify Receipt arrives, `director` runs `ab merge approve build-A` first, lands it, and then releases B/C/D.
- **Reconciliation:** When a rebase is required, the Build Lead spawns `reconciler` (or `coder`) to rebase/resolve conflicts and produce a fresh Verify Receipt (and re-run `code-reviewer`/`tester` if conflict resolution was non-trivial).

---

## 5. Integration Branches

For multi-ticket initiatives that should integrate and verify together before touching the repository's base branch, Autobuild supports **Integration Branches** — ordinary parent Builds whose branch (`ab/<parent>`) is targeted by child Builds:

1. **Creation:** Director starts a parent Build targeting the base branch (`ab build start <parent-ticket> --slug <parent>`), then starts child Builds targeting the parent's branch (`ab build start <child-ticket> --target ab/<parent>`).
2. **Child landings into the parent worktree:** When a child Build finishes verification, review, and acceptance, Director runs `ab merge approve <child>`. Because `ab/<parent>` is checked out in the parent's linked worktree, Autobuild acquires both `merge:ab/<parent>` and `worktree-write:<parent>`, verifies the parent worktree is clean, merges the child directly inside the parent worktree (aborting cleanly on conflict), and cleans up the child worktree/branch.
3. **Parent Lead wakes & verify invalidation:** After a child lands, Autobuild updates the parent's `head_sha`, invalidates any stale `verify_status` (resetting to `none` and reverting `ready_to_merge` to `active`), and posts a landing notice mentioning `@lead:<parent>` in `#build-<parent>` with the child slug, merged SHA, and `(landed/total)` progress (counting non-aborted children consistently with the Mission Control TUI). Any in-flight verification, review, or acceptance in the parent worktree is now stale.
4. **Active-children merge guard:** `ab merge approve <parent>` refuses while any non-merged, non-aborted child Build still targets `ab/<parent>`, listing each active child. Aborting or merging all remaining children clears the guard (or Director/User can explicitly override with `--allow-active-children`).
5. **Final verification & landing:** Once all non-aborted children have settled, the parent Lead runs `ab verify` on the integrated `HEAD` plus integration code review and acceptance testing, then requests final merge from `@director` in `#merges`.

---

## 6. Handling Adaptations & Exceptions

When something unexpected happens (e.g., a broken external dependency on `main`, a flaky unrelated test blocking every build, or a ticket that turns out to be two tickets):
- Specialists escalate to their **Build Lead** in `#build-<slug>`.
- The **Build Lead** can adjust tactics locally (retry with different instructions, spawn a diagnostic helper, re-scope an implementation plan) or escalate to **`director`** in `#escalations`.
- The **Director** can coordinate across builds (e.g., pause new dispatches while a fix build lands for a broken target branch, or grant a temporary budget increase via `ab build budget`) and escalates to **`user`** whenever product intent, scope, or a safety-gate waiver is required.
- Any temporary policy waiver is recorded explicitly as a message/record on the Board so the audit trail shows *who* waived *what* and *why*.

---

## 7. Skills & Packaging

- Product default skills ship with Autobuild (`director`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`) and are installed/vendored into a consuming repository via `ab init` so teams can inspect and customize them for their own codebase.
- Repository-specific instructions (how to run the app for acceptance testing, local coding conventions, domain rules) stay in the consuming repository's own docs/skills — never hardcoded in Autobuild's product skills.

---

## 8. `[OPEN]` Post-Bootstrap Questions

- **External ticket adapters:** First external ticket source once self-hosting (likely GitHub Issues via an out-of-process stdio/HTTP adapter) and whether `#intake` auto-wakes a reactive Director or stays opt-in.
- **Dedicated spec-grooming skill:** Whether `director` handles grooming directly or delegates to a reusable `spec` skill.
