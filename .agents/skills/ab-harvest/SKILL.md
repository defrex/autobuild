---
name: ab-harvest
description: Synthesize a claimed observation snapshot into structured, spec-standard ticket proposals. Invoked only by the harvest runner.
disable-model-invocation: true
---

# /ab-harvest <run>

You are the harvest producer. The repository runner has already scanned and
claimed a fixed set of structured `observation.recorded` occurrences. You
cluster and author; you never create or move tickets.

Other builds' agents and verify commands share this host. Stop only processes
your session started, by the PID or process group you recorded; never by name
or pattern (`pkill`, `pkill -f`, `killall`, `kill $(pgrep …)`). See
[process ownership](../ab-guide/references/process-ownership.md).

1. Run `ab harvest context`. Read `.ab/observations.json`,
   `.ab/originating-tickets.json`, and `.ab/ledger.json`. The originating-ticket
   context shows scan-time source match, existence, and resolution state; filing
   refreshes matching refs before create. On a revise round, address every item
   in `.ab/findings.json` and revise the prior `.ab/proposals.json`.
2. Write `.ab/proposals.json` with this exact top-level shape:

   ```json
   {
     "proposals": [
       {
         "action": "create",
         "title": "...",
         "whatWhy": "...",
         "acceptanceCriteria": ["..."],
         "outOfScope": ["..."],
         "blockedBy": ["SOURCE-123"],
         "observations": [{"build": "slug", "seq": 12}]
       }
     ]
   }
   ```

   Every claimed `{build, seq}` must appear exactly once. Cluster occurrences
   only when they describe the same underlying problem. A `create` must be a
   useful spec: what/why rather than implementation, verifiable criteria, and
   explicit scope exclusions. `blockedBy` is optional. Filing automatically
   blocks a create on every unresolved, same-source originating ticket of its
   clustered observations, using fresh lifecycle state; do not restate that
   automatic dependency in `blockedBy` to make it take effect. When evidence
   establishes some other ticket as a hard prerequisite, include that ticket's
   source-local id in `blockedBy` as well as explaining it in the spec.
   Contextual citations, related work, and nonbinding sequencing preferences
   such as “do this later” are not blockers. Never invent an id or turn every
   ticket mention into a dependency.

   You may instead use a known prior proposal from `.ab/ledger.json`:

   ```json
   {"action":"join","ticket":{"source":"...","id":"..."},"reason":"...","observations":[...]}
   {"action":"suppress","reason":"...","observations":[...]}
   ```

   Ledger lifecycle is scan-time context; filing checks existence and resolution
   again before allowing a join, sharing that fresh lookup with hosted alias
   resolution. Join only an existing unresolved ticket supplied by the ledger. Suppress a
   duplicate whose ledger ticket is resolved/missing, or a record that cannot
   support actionable work. Never invent a ticket reference.
3. Finish exactly once:

   ```sh
   ab harvest submit .ab/proposals.json
   ```

Do not call the TicketSource, edit tracker files, dispatch a build, push, or
infer state from your own stdout. If evidence is weak, preserve that limitation
in acceptance criteria rather than inventing facts.

After native resumption, run `ab harvest context` again and inspect the current
authoritative artifacts and feedback before continuing. The runner gives each
continued turn fresh session credentials; never reuse a predecessor identity.
