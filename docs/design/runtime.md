# Design: Local Runtime & Guardrails

The **Runtime** is the deterministic local supervisor that bridges the durable Board, local Git worktrees, native coding-agent CLIs, verification scripts, and hard safety guardrails.

---

## 1. Supervision & Reactive Dispatch

A lightweight local daemon (`ab up` / `ab serve` `[OPEN]` exact command name) runs for a repository and executes four small loops:

1. **Wake dispatcher:** Watches the Board's Wake queue and spawns one agent turn per runnable target (respecting global concurrency limits and per-agent turn leases).
2. **Timer wheel:** Promotes due Timers into Wakes.
3. **Specialist tracker:** Monitors spawned Specialist subprocesses; when a Specialist exits, records its transcript/metrics, posts a completion summary or failure notice to the build thread if the Specialist did not post cleanly, and enqueues a Wake for the Build Lead.
4. **Optional intake watcher (`[OPEN]`):** Polls or receives webhooks from the configured ticket source and posts newly ready tickets to `#intake` (waking `director`).

No LLM runs inside these loops. When no builds are active and no messages arrive, the daemon consumes near-zero CPU and zero model tokens.

---

## 2. Local CLI Runner Adapters

Autobuild 2.0 invokes native local CLIs on the host machine so users leverage their existing subscriptions, toolchains, and logins (`claude`, `codex`, `agy`, etc.).

Every runner implements one minimal adapter contract:
- **Inputs:** Working directory (worktree), role prompt/skill + turn context, scoped `AB_*` environment variables, optional model/effort override, optional session ID (if resuming `[OPEN]`), and timeout.
- **Outputs:** Exit status, captured structured/raw transcript saved to the Board's artifact store, token/duration telemetry (when exposed by the CLI), and final assistant text fallback.

Roles map to runners/models in repository config (e.g., Claude for producing roles, Codex for reviewing roles, with fallback alternates on quota/rate-limit errors).

---

## 3. Git Worktrees & Branch Isolation

- Each Build gets an isolated Git worktree checked out on a dedicated branch (e.g., `ab/<slug>`) rooted at the ticket's target branch (`main`, `main-v2`, etc.).
- Specialists spawned within a Build run inside that Build's worktree.
  - **Concurrency within a build:** Read-only specialists (e.g., `plan-reviewer`, `code-reviewer`) can run safely against a commit; mutating specialists (`coder`, `reconciler`) must not mutate the same worktree concurrently (enforced by a worktree write lease or Lead discipline).
- **Merge execution:** When `director` authorizes a merge (via `ab merge approve <build>`), deterministic runtime code:
  1. Acquires the target-branch merge lease.
  2. Verifies a passing **Verify Receipt** exists for the exact commit SHA being merged (unless an explicit human/director waiver is recorded).
  3. Performs the merge into the target branch. **Bootstrap uses local Git merges** (merging/fast-forwarding into the local target branch, e.g., `main-v2`); **GitHub pull requests** are layered on once Autobuild 2.0 is self-hosting.
  4. Releases the lease, updates the Build record to `merged`, cleans up the worktree, and posts confirmation to `#merges` and `#build-<slug>`.

---

## 4. Tamper-Evident Verification (`ab verify`)

Rather than making verification a rigid kernel phase, the repository defines a deterministic verification script (or named commands in config), and **any agent** (typically the `coder`) can invoke `ab verify` inside the build worktree.

What `ab verify` guarantees deterministically:
1. Checks working-tree cleanliness (or explicitly marks receipts from a dirty tree as `dirty` so they cannot satisfy a merge gate).
2. Captures the exact `HEAD` commit SHA and Git tree hash before and after execution.
3. Executes the configured check commands outside the agent's control, streaming/saving full logs to the Board's artifact directory.
4. Writes an immutable **Verify Receipt** to the Board (`receipt_id`, `build_id`, `commit_sha`, `tree_sha`, `clean`, `commands[]`, `passed`, `duration_ms`, `log_ref`) and automatically updates `verify_sha` / `verify_status` on the Build record.

The `code-reviewer`, `tester`, `lead`, `director`, and deterministic merge gate never take an agent's word that tests passed — they check the Receipt for `HEAD`.

---

## 5. Budgets & Circuit Breakers

Because coordination is agent-led, deterministic budgets prevent runaway loops:
- **Per-build turn budget:** Maximum total agent turns (Lead + Specialists combined) before the Runtime pauses wakes for that build and posts an alert to `#escalations`.
- **Per-turn wall-clock timeout:** Prevents hung CLIs or stuck test processes from holding a slot forever.
- **Global concurrency cap:** Maximum simultaneous CLI subprocesses across all active builds.
- **Explicit top-up:** The `director` (within configured policy bounds) or `user` can grant additional turns to a paused build, immediately resuming wakes.

---

## 6. `[OPEN]` Design Questions

- **Fresh turns vs. native CLI session resume:** Should `director` and `lead` turns always run as fresh CLI invocations reconstructed from the Board (maximum predictability, zero hidden state), or optionally resume a native CLI session ID for prompt-cache efficiency with automatic fallback to fresh reconstruction?
- **Verification scope for large repos:** Should `ab verify` run a single repo-owned script (e.g., `./scripts/verify.sh`), or support lightweight named checks/path filters declared in config?
- **Out-of-process extension protocol:** Define the minimal stdio JSON / HTTP contract for external ticket sources, custom runners, and bridges once the bootstrap loop is running.
