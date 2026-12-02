/** Declared divergences between the canonical reducer values this service
 * serves and the frozen contracts of still-supported published clients.
 *
 * A site is `${reducer}:${path}`. The path starts at `$` and uses `.prop` for an
 * object property, `[]` for an array element and `[*]` for a record entry. A
 * literal site names the property (or array element) holding the literal; an
 * event or ledger variant site names the slot holding the object.
 *
 * - `map` rewrites a widened literal to an older one that behaves the same for
 *   older readers, when the release can represent the target.
 * - `omit` removes an optional descriptive property holding a listed literal.
 * - `refuse` records a deliberate decision that no older equivalent exists: the
 *   canonical answer goes back unchanged and the client raises its typed
 *   incompatibility. Refuse entries change no served value; they document the
 *   decision and are the oracle for the populated coverage sweep.
 *
 * The sweep in `released-value-coverage.integration.test.ts` fails on any
 * populated variant that a supported contract cannot represent at an
 * undeclared site, and on any entry here that no sample exercises. */
export type ReleasedValuePolicy =
  | {
      kind: 'map'
      sites: readonly string[]
      map: Readonly<Record<string, string>>
      reason: string
    }
  | {
      kind: 'omit'
      sites: readonly string[]
      values: readonly string[]
      reason: string
    }
  | { kind: 'refuse'; sites: readonly string[]; reason: string }

export const RELEASED_VALUE_POLICY: readonly ReleasedValuePolicy[] = [
  {
    kind: 'map',
    sites: ['repositoryReadFacts:$.sandboxes[].state', 'sandboxStates:$[].state'],
    map: { provisioning: 'stopped', failed: 'stopped' },
    reason:
      'Every supported release knows released, stopped and live. A provisioning or failed sandbox has no usable live environment, which older readers spell stopped: their repository status shows it as stopped, dispatcher idle settlement acts only on live, and an operator open of a stopped environment ensures it again, which is what a failed or unfinished one needs.',
  },
  {
    kind: 'map',
    sites: ['repositoryReadFacts:$.deferredWork.builds[].step'],
    map: { launch: 'resume' },
    reason:
      'A launch the work deadline cut (#1415) is carried like any other deferred start. Released readers serve every carried entry through the lease sweep, re-deriving the decision from build state, and use the step only to name it; a resume entry takes exactly that path. They drop the optional cut instance, so they never release a cut holder: its lease expires and their ordinary sweep fences it.',
  },
  {
    kind: 'refuse',
    sites: [
      'leafRestack:$.active.trigger',
      'leafRestack:$.gates[*].trigger',
      'leafRestack:$.intent.trigger',
      'leafRestack:$.completed.trigger',
      'buildStreamSeed:$.restack.active.trigger',
      'buildStreamSeed:$.restack.gates[*].trigger',
      'buildStreamSeed:$.restack.intent.trigger',
      'buildStreamSeed:$.restack.completed.trigger',
      'buildReadFacts:$.log.restack.active.trigger',
      'buildReadFacts:$.log.restack.gates[*].trigger',
      'buildReadFacts:$.log.restack.intent.trigger',
      'buildReadFacts:$.log.restack.completed.trigger',
    ],
    reason:
      'Restack triggers drive engine decisions. The current engine recognizes and resumes a wait-resume restack by its trigger (engine wait restacks, log-index reverification, ticket-wait), so an older engine continuing it as verify-entry would write restack facts a newer kernel reads differently. Releases before 1.8 that predate wait-resume refuse.',
  },
  {
    kind: 'map',
    sites: [
      'build:$.answeredEscalations[].resolution',
      'buildReadFacts:$.state.answeredEscalations[].resolution',
      'buildStreamSeed:$.build.answeredEscalations[].resolution',
      'buildReadFacts:$.publication.retries[].payload.resolution',
    ],
    map: { 'accept-target': 'retry' },
    reason:
      'Released readers (engine, ab context, build control, dashboard) act only on guidance, dismiss-finding and revise-spec answers; retry and accept-target both fall through every one of those checks, so they behave identically. Mapping to guidance would make older ab context surface the answer as phase guidance.',
  },
  {
    kind: 'omit',
    sites: [
      'build:$.verify.results[].skipCause',
      'buildReadFacts:$.state.verify.results[].skipCause',
      'buildStreamSeed:$.build.verify.results[].skipCause',
      'buildReadFacts:$.summaryHistory[].result.skipCause',
      'buildReadFacts:$.log.verifyCompleted[].skipCause',
    ],
    values: ['clean-restack-policy'],
    reason:
      'Released readers decide on a skipped result by its outcome alone: their engine counts any skipped step as satisfied, and only the dashboard reads skipCause, to pick a post-reconcile skip reason for display. A clean-restack skip without its cause is still a satisfied skipped step with its reason, so dropping the cause changes no decision.',
  },
  {
    kind: 'refuse',
    sites: [
      'build:$.openEscalations[].policyCause',
      'buildReadFacts:$.state.openEscalations[].policyCause',
      'buildStreamSeed:$.build.openEscalations[].policyCause',
      'build:$.answeredEscalations[].policyCause',
      'buildReadFacts:$.state.answeredEscalations[].policyCause',
      'buildStreamSeed:$.build.answeredEscalations[].policyCause',
      'build:$.verifyStage.superseded[].escalation.policyCause',
      'buildReadFacts:$.state.verifyStage.superseded[].escalation.policyCause',
      'buildStreamSeed:$.build.verifyStage.superseded[].escalation.policyCause',
    ],
    reason:
      'policyCause drives engine decisions, so a release that predates a cause refuses rather than losing it: released engines read an absent cause with no round on a reconcile policy escalation as the legacy reconcile-no-progress marker, and the current engine keeps target-rewritten escalations out of deduplication history. Omitting or substituting the cause would change those decisions.',
  },
  {
    kind: 'refuse',
    sites: ['buildReadFacts:$.terminalEvent', 'buildStreamSeed:$.terminalEvent'],
    reason:
      'The schema types the slot as any build event, but the fold stores only build.completed or build.aborted, which every release knows; any other value is not one this service writes.',
  },
  {
    kind: 'refuse',
    sites: ['runtime', 'start', 'latestStart', 'stop', 'tick', 'completed'].flatMap((slot) => [
      `dispatcherRunFacts:$.${slot}`,
      `repositoryReadFacts:$.recentRuns[][].${slot}`,
    ]),
    reason:
      'The schema types each dispatcher run slot as any repository event, but the fold stores only the dispatcher run, runtime, stop and tick events every release knows; any other value is not one this service writes.',
  },
  {
    kind: 'refuse',
    sites: [
      'buildReadFacts:$.workspacePreservation',
      'buildReadFacts:$.latestWorkspace',
      'buildReadFacts:$.restackHistory[]',
      'buildReadFacts:$.reconcileHistory[]',
      'buildReadFacts:$.publication.ledger[]',
    ],
    reason:
      'Decisive workspace, restack, reconcile and publication history: an event or ledger variant the release predates has no older equivalent, so the client must refuse rather than misread it.',
  },
]

export function policyBySite(
  policy: readonly ReleasedValuePolicy[],
): ReadonlyMap<string, ReleasedValuePolicy> {
  const bySite = new Map<string, ReleasedValuePolicy>()
  for (const entry of policy)
    for (const site of entry.sites) {
      if (bySite.has(site)) throw new Error(`released-value policy declares ${site} twice`)
      bySite.set(site, entry)
    }
  return bySite
}

export const RELEASED_VALUE_POLICY_BY_SITE = policyBySite(RELEASED_VALUE_POLICY)
