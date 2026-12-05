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
