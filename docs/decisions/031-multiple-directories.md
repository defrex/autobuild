# ADR 031: One Board across directories

Product: Decided 2026-12-29. This amends the single-checkout assumptions of ADRs 001–003, 008, 010, 015, 017, 021, 023–025, 027, 028 and 030. Existing installations keep their behavior during migration.

## Context

A ticket may touch three repositories, or none. A team may want a single intake conversation before it knows which checkouts need edits. A machine administrator called from a build must launch with the administrator's own local instructions. Runners discover instructions and skills at launch, and one turn can answer wakes from multiple channels.

## Decision

One local supervisor and Board can serve multiple directories. Keep four decisions independent.

| Question | Durable answer | Who chooses |
|---|---|---|
| Where will this agent run? | Instance launch directory | Role home for a default instance, creator for an assignment |
| Who coordinates delivery? | Build Lead and ticket channel | Intake |
| Who handles escalation and approves landings? | Project Lead identity on the Build | Intake, inherited for subtickets by default |
| What lands where? | Zero or more named Git changes per Build, each with a repository and target | Agents following local skills |

**Project Lead** replaces Director. “Project” describes responsibility. There is no Project table, mandatory parent directory or fixed reporting tree. An optional top-level agent can delegate to several Project Leads. A standalone agent can serve all of them. Contact grants no authority to instantiate the recipient.

A channel-selected directory would let a caller change another agent's instructions and makes coalesced wakes ambiguous. A fixed directory per role prevents reuse in worktrees. Persist the directory on the instance instead. A launch directory controls discovery, not filesystem isolation.

Put the opinionated roster into generated configuration. Retain shared defaults and skills for policy. Keep deterministic identity, admission, claims, receipt validation, merge fencing and restart recovery in core. A single-repo installation still prepares one worktree at intake. Other skills may defer that choice, delegate without Git or use several repos. Never split a ticket into parallel channels just to obtain more checkouts.

## Consequences and rollout

1. Resolve explicit rosters and profile sources, establish Board discovery independent of cwd and migrate existing identities without losing outstanding work. See [setup](../design/setup.md) and [runtime](../design/runtime.md).
2. Persist instances, qualified tickets, Build ownership and changes. Existing rows with a worktree become one-change Builds. Keep legacy callers working when there is one unambiguous target. See [Board](../design/board.md) and [tickets](../design/tickets.md).
3. Separate coordination from Git operations. Partial landing is durable. There is no atomic cross-repo merge. See [workflow](../design/workflow.md) and [forge](../design/forge.md).
4. Expose the same model through [interfaces](../design/interface.md), canonical skills and tested setup recipes. Release the new setup defaults only once the complete path works. A plan or migration must never silently enable a new actor, execute an imported schedule or redirect a pending merge.

## Acceptance scenarios

- **Existing checkout.** Upgrade a shared and a personal installation with a customized Director, a pending wake and a live build. Preserve authority, history, local overrides, effective runner settings, verification evidence and the original checkout. A new single-repo user still starts with one command.
- **Shop.** One ticket spans API, web and mobile. Investigate three, change two, run two coders in one channel. Land API, restart with web failing, repair web and close once. Add a subticket targeting an API integration branch and another targeting web's base. A coordination-only parent needs no branch.
- **Personal Board.** Combine a shared Shop setup, a single-repo Docs setup and a private sysadmin. A top-level chat delegates to both leads. Same-number tickets stay distinct. Contact sysadmin from both Builds, verify its home and refuse cloning it. Send an anonymous helper to a plain folder without creating a ticket or Git metadata.
