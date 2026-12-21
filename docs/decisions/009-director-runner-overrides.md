# ADR 009: Director-Driven Runner Overrides & Deterministic Director Fallback

**Status:** Decided

## Context

On 2026-12-04 an `agy` 429 individual-quota window stalled `ticket-adapter-host`: the `coder` turn failed, the woken `lead` turn hit the same 429, its wake was consumed, and the build sat idle after the quota reset until manually nudged. Autobuild 1.x handled this with per-role ordered `alternates` plus provider-specific failure classification (quota/5xx/ENOENT eligible; timeout/auth/config not). Porting that engine to 2.0 would hardcode provider policy and error taxonomies into the runtime — the rigid deterministic workflow style 2.0 exists to replace.

## Decision

1. **Model/provider policy is soft and Director-owned.** Director swaps runners/models on the fly through ephemeral Board-backed overrides (`ab runner override <scope> ... [--ttl]`, `ab runner clear`, `ab runner list`) scoped to `director`, `default`, or a role. Overrides live in the Board, not `autobuild.toml`, so temporary swaps never require commits to the base branch.
2. **Failed `lead` turns escalate to Director** with a bounded failure snippet in `#escalations`, so no build silently stalls on a consumed wake. Director decides what to do (override, timer, nudge).
3. **Director gets one deterministic safety net.** Because Director cannot fix its own provider outage, a reactive Director turn that fails *for any reason* or exceeds a liveness timeout (`fallback_after_seconds`) is re-run on `[director.fallback]`, which stays in effect as an auto-expiring `director` override for `fallback_cooldown_seconds`, counted from the first fallback launch (the override is recorded pending until then, so it cannot lapse before the fallback ever runs). If the fallback also fails, the user is notified in `#general` and a cooldown timer re-wakes Director later.
4. **No error classification anywhere.** Any non-success (non-zero exit, spawn error, timeout) is treated the same. Interpreting error text is the Director's job, not the runtime's.
5. **Resume failures retry fresh first ([ADR 010](010-interrupted-turn-resume.md) D1).** A turn that *resumed* a native session and then fails (outcome `failed`) gets one fresh retry on the same runner before rules 2 and 3 apply: the failed resumed `lead` turn is not escalated, and the failed resumed Director turn does not fail over. If that fresh retry fails, rules 2 and 3 apply as usual. A resumed turn that times out (or a liveness-killed Director turn) is not a resume failure and follows rules 2 and 3 directly.

Full semantics: [`design/runtime.md`](../design/runtime.md) §2 "Runner Selection, Director-Driven Overrides & Director Fallback".

## Consequences

- 1.x `roles.*.alternates` remains unsupported; `config_warnings` should point to `ab runner override` / `[director.fallback]` instead.
- Recovery from worker-provider outages depends on Director being alive, which is exactly what the Director fallback guarantees; operators should configure `[director.fallback]` on a different provider than `[director]`.
- Misclassified-but-harmless failures (e.g., a bad prompt causing a non-zero exit) may trigger a Director failover; this is accepted in exchange for simplicity and is bounded by the cooldown.

## Amendment (2026-12-08): per-spawn and per-build overrides

### Context

Repo-wide overrides route every build at once. Neither the Director nor a Build Lead could send one ticket or one specialist job to a different runner or model without affecting concurrent builds. Autobuild 1.x solved per-ticket routing with declarative `[profiles.<name>]` tables in `autobuild.toml`. 2.0 keeps `autobuild.toml` as the default policy and keeps routing policy (by label, path, complexity or task) in skills (`## Repository Customizations`). Agents apply that policy with CLI flags.

### Decision

1. **Per-spawn overrides.** `ab spawn <role> [--runner <spec>] [--model <model>] [--arg <arg>]...` routes one specialist job. The request is persisted on `specialist_jobs.spawn_override` and folded at every launch of that job and its successors.
2. **Per-build overrides.** `ab runner override --build <slug> <scope> [--runner] [--model] [--arg]... [--ttl] [--reason]` routes one build without touching its siblings. The scope is `default` or a non-Director role (`lead` included). `director` is repo-wide only. Rows live in `build_runner_overrides`.
3. **Precedence.** Highest first: per-spawn → per-build role → per-build default → repo-wide role → repo-wide default → config (`.autobuild/local.toml` merged over `autobuild.toml`, runtime.md §6). It is implemented as a fold, lowest layer first:
   1. The repo-wide first match (`<role>` then `default`) applies **wholesale**, unchanged from the original decision.
   2. The per-build `default` row, then the per-build `<role>` row, then the per-spawn request each apply **partially** (rule 4).

   The Director consults only the repo-wide `director` scope.
4. **Partial-vs-wholesale rule** (per partial layer, against whatever resolved below it):

   | Layer sets | Runner | Model | Args |
   |---|---|---|---|
   | `--model` only | kept | replaced | kept |
   | `--arg` only | kept | kept | **replaced** |
   | `--runner` equal to the resolved runner | kept | kept, or `--model` | kept, or `--arg` |
   | `--runner` different from the resolved runner | replaced | `--model` or none | `--arg` or none |

   - A runner change drops **everything** inherited: model and args never cross runners. This extends the original "an incompatible model is never carried across a runner change".
   - `--arg` values **replace** inherited args whether or not the runner changes. Inherited args survive only when no `--arg` is passed.
   - **Known limitation:** clearing inherited args while keeping the runner is not supported.
   - Repo-wide overrides stay wholesale with `--runner` required.
5. **Continuations.** A successor job (automatic resume, fresh retry, or `ab spawn <role>` continuing an interrupted job) inherits its predecessor's request. `ab spawn <role>` inherits it **only when no override flag is passed**. Any of `--runner/--model/--arg` replaces the previous request wholesale; it is never merged. For example, `--model m3` after `--runner codex --model m2` requests `{model: m3}` over the current lower layers, so the runner falls back to whatever they resolve. Restate `--runner codex` to keep it. Resume eligibility compares the folded runner and model.
6. **Authority.** Director and User may use every scope. A Lead may pass override flags only to `ab spawn` on its own build (`lead:<slug>` on build `<slug>`). The check runs before any spawn-related write. `ab runner *` stays Director/User-only.
7. **Provenance.** `turn_runs.override_scope` keeps naming the repo-wide row. `turn_runs.runner_args` records the effective args. `turn_runs.override_layers` (versioned JSON) records the contributing per-build scopes and the per-spawn request. The launch transaction always takes them from its own capture. Preview and capture share one resolution target, and the full runner/model/args comparison refuses a launch whose inputs changed in between (`RunnerChanged`).
8. **No declarative profiles.** `[profiles.*]` and 1.x `alternates` stay out of scope. Routing policy is a skill, not config.

### Consequences

- `ab runner clear --all` clears repo-wide and per-build rows in one transaction. `ab runner clear --build <slug> <scope>|--all` clears one build's rows only. It never bumps a revision, lifts the Director fallback hold or wakes anyone.
- Per-build rows of merged or aborted builds are pruned silently. Expired per-build rows get an expiry notice. Per-build rows have no revision counter, because only the Director has a failover CAS.
- `ab runner list --json` is an array of objects discriminated by `kind` (`repo` | `build` | `job`). Repo objects keep every earlier field, so consumers must select on `kind` before `scope`.
- **Version skew:** a dispatcher running an older binary tolerates the new table and columns but does **not** honour per-build or per-spawn overrides. It launches the repo-wide or config runner. Restart `ab up` after upgrading.

## Amendment (2026-12-21): required expiry for repo-wide overrides & Director prompt visibility

### Context

Repo-wide overrides (`ab runner override <scope> ...` without `--build`) previously allowed omitting `--ttl`, creating indefinite Board rows (`expires_at IS NULL`) that silently shadowed `autobuild.toml` and `.autobuild/local.toml` until someone noticed and ran `ab runner clear`. In addition, fresh reactive Director turns never saw active overrides in their prompt, so the Director had no ambient reminder across turns that an override was still in effect.

### Decision

1. **Repo-wide overrides require `--ttl <duration>` (> 0).** Enforced across the CLI (`ab runner override <scope>` without `--build`), `Service::runner_override`, and `Board::set_runner_override` (`NewRunnerOverride.ttl_seconds: i64`). No hard upper TTL cap is imposed in core — the goal is to force a conscious expiry decision; permanent role/model changes belong in `autobuild.toml` (shared) or `.autobuild/local.toml` (local), both of which hot-reload. The missing-`--ttl` error points to `--ttl` for temporary overrides and `autobuild.toml` / `.autobuild/local.toml` for permanent changes.
2. **Per-build overrides keep `--ttl` optional.** `ab runner override --build <slug> <scope> ...` is already bounded by its build's lifetime (rows are deleted automatically when the build is `merged` or `aborted`), so per-ticket model routing does not need a wall-clock TTL. `--ttl` remains optional on `--build` for shorter windows (such as a quota reset affecting one build).
3. **Expiry format stays strictly `--ttl <duration>`.** Uses the existing duration parser (`s`, `m`, `h`, or bare seconds); no `--until` timestamp flag.
4. **Backward compatibility for legacy rows.** `runner_overrides.expires_at` stays nullable in SQLite (pending system failover rows also have `expires_at IS NULL` until activation, and no destructive migration drops pre-existing manual rows). Pre-existing activated rows with `expires_at IS NULL` remain readable and clearable via `ab runner clear`, and render as `no expiry (legacy)` in human output.
5. **Director prompt visibility (`## Active Runner Overrides`).** Reactive Director turns (both fresh and resumed/continuation prompts) include a `## Active Runner Overrides` section whenever at least one active repo-wide override, active per-build override, or active Director fallback hold exists — and omit it when none exist (matching `## Pending Timers` and `## Restart Ready`). The section lists each active repo-wide override (scope, runner/model/args, actor, remaining expiry or pending state, and reason), any active per-build overrides, and any active Director fallback hold, along with a short reminder to clear overrides early with `ab runner clear` once no longer needed. A read error omits the section rather than blocking Director dispatch.
6. **Skills & guide.** Canonical `skills/director/SKILL.md` and `skills/guide/` document `--ttl` as required for repo-wide overrides, steer permanent changes to `autobuild.toml` / `.autobuild/local.toml`, and reference `## Active Runner Overrides`.

### Consequences

- Invoking `ab runner override <scope>` without `--build` and without `--ttl` now fails instead of setting an indefinite override.
- Existing tests or scripts that set repo-wide overrides without `--ttl` must supply an explicit `--ttl`.
- No SQLite schema migration or version-skew breakage: existing databases open cleanly and legacy `NULL`-expiry rows remain clearable.
