---
name: ab-tickets
description: Universal ticket-authoring guidance for Autobuild, for any kind of work and any ticket source. Covers what makes a ticket actionable (goal and context, scope and non-goals, verifiable acceptance criteria), status, blocker, parent and link discipline, and software specifications as a common specialization. Use when filing, grooming, splitting or reviewing a ticket (`ab ticket create` / `ab ticket update`), or when judging whether a ticket is ready.
---
<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of this file; change the text above it only to deliberately change a default. -->

# Tickets (`ab-tickets`)

How to write a ticket that an agent or a person can pick up and finish without asking what was meant.
Tickets are the unit of work Autobuild dispatches, and their body is opaque Markdown: this skill, not core code, defines what a good one holds.

If you read this file from a user-level install (`~/.agents/skills/ab-tickets/`), also read `.autobuild/skills/ab-tickets/SKILL.md` in the current repository when it exists.
Its `## Repository Customizations` hold that repository's ticket standard and take precedence.

`ab-tickets` is a reference skill, not a role.
It is never a Board actor and is never spawned: `ab spawn tickets`, `[roles.tickets]` and `ab runner override tickets` are all rejected.

Describe one outcome across repositories. Separate investigation from edits, identify dependencies, order and joint acceptance, and use neutral intermediate PR references such as `Refs #25`. Close once through the Build outcome. Short IDs suffice when unique.

On a profile Board, use `--source <binding>` for creation and whenever a short ID is ambiguous. Copy `ticket_ref` from `ticket show --json` into `[label](ticket:<ticket_ref>)`. Keep parents and blockers in the selected tracker. A node may coordinate children without an integration branch.

## What a Ticket Needs

A ticket is ready when someone who never saw the conversation behind it could finish it and prove it done.

1. **Goal and context.**
   Say what outcome is wanted and why it matters now.
   Link the sources a worker needs: related tickets, documents, designs, prior discussion or the report that prompted it.
2. **Scope and explicit non-goals.**
   Name what is in scope, and list the nearby work that is deliberately out of scope.
   Non-goals stop a worker from widening the change and a reviewer from asking for it.
3. **Acceptance criteria (definition of done).**
   List concrete outcomes that can each be checked on their own, by someone other than the author.
   Prefer observable results ("the report lists every overdue invoice") over activity ("look into invoices").
   When a criterion needs judgment, say who judges it and against what.

Keep one outcome per ticket.
If the criteria describe several independently shippable results, split the ticket (see "Metadata and Linking").
Settle open decisions before a ticket is ready, or name them in the body as decisions the worker may make within stated bounds.

## Metadata and Linking

Record structure in ticket metadata, not only in prose: Autobuild schedules from metadata and cannot read intent out of a sentence.

- **Status.**
  `triage` holds an undecided idea or report, `icebox` holds accepted work that is deliberately not scheduled, and `ready` means the ticket meets "What a Ticket Needs" and may be dispatched.
  Only move a ticket to `ready` when it is actionable as written.
- **Duplicates first.**
  Search before you file, and update or link an existing ticket instead of opening a second one.
- **Prerequisites are blockers.**
  When work cannot start until another ticket is done, record it with `--blocked-by <id>` at creation or `ab ticket block <id> --by <id>` later.
  A prerequisite written only in prose is invisible to scheduling.
- **Decomposition.**
  For a larger outcome delivered in pieces, file a parent with `--kind node` whose body holds the overall goal and completion criteria, and file each piece with `--parent <id>`.
  Each child is a full ticket in its own right.
- **Links.**
  Refer to other tickets as `[<id>](ticket:<id>)` so they are clickable in Autobuild's interfaces.
- **Labels.**
  The configured ticket source may add labels of its own (`scope_label`, `create_labels`).
  Do not strip or duplicate them; add only the labels the work itself needs.
- **Long bodies.**
  Pass a long body with `--body-file <path>`, or on stdin with `--body -`, rather than squeezing it into one quoted argument.

```sh
ab ticket search "<terms>"
ab ticket create "<title>" --body "<body>" --status triage
ab ticket create "<title>" --body-file <path> --status ready --blocked-by <id>
ab ticket create "<title>" --body-file <path> --kind node
ab ticket create "<title>" --body-file <path> --parent <id>
ab ticket update <id> --status ready
ab ticket block <id> --by <id>
```

Run `ab ticket create --help` to confirm the flags your installed version accepts.

## Software Specifications

Software changes are the most common specialization of a ticket.
Beyond "What a Ticket Needs", a software ticket usually also names:

- the interfaces it affects (commands, APIs, configuration, data formats, user interface);
- compatibility expectations and any migration for existing users or data;
- how the change is verified (the tests or checks to add or run);
- the documentation that must change with it.

Other domains have their own specializations, such as a research brief's sources and deliverable format or an operations task's rollback plan.
Record a repository's own ticket standard, template or required sections in `## Repository Customizations` below.

## Repository Customizations

This section holds this repository's policy for this skill.
Where it conflicts with the defaults above, this section takes precedence.

- **Product vs. Repo.** Start every ticket title and the first line of its body with the same prefix, `Product:` for what ships to everyone or `Repo:` for how we run Autobuild here. See `AGENTS.md` and ask if the boundary is unclear. Keep this repository’s tracker, labels, verify commands, branch habits and merge policy out of Product tickets. File local adoption separately as `Repo:`.
- **Docs first.** Before filing an implementation ticket for an architectural or behavioral change, settle the design in `docs/`, resolve relevant `[OPEN]` items, add or update ADRs and commit those decisions to `main`. Link the governing ADR or design doc in the ticket.
- **Test flakes go straight to `ready`.** For a flake observed during `ab verify` or a build, search for an open ticket first. Reuse it and promote it from `triage` to `ready` if needed. Otherwise file with `ab ticket create --status ready --priority normal` (not `--status triage`) so it enters Queue Promotion immediately.
- **Tracker scope.** Use `ab ticket create` for Autobuild work. It automatically scopes GitHub Issues with the default `scope_label = "autobuild"`. Never use `gh issue create` to file an out-of-scope issue intended for Autobuild.
