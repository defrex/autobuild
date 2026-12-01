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
      'Every supported release knows released, stopped and live. A provisioning or failed sandbox has no usable live environment, which older readers spell stopped; dispatcher idle settlement acts only on live.',
  },
  {
    kind: 'map',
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
    map: { 'wait-resume': 'verify-entry' },
    reason:
      'A wait-resume restack conflicts before any verification on the new base, exactly like a verify-entry one; leaf-restack-state treats the two triggers identically.',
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
      'Both answers resume the build without phase guidance; mapping to guidance would make older ab context surface the answer as phase guidance.',
  },
  {
    kind: 'omit',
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
    values: ['wait-unresolvable', 'measurement-failed', 'target-rewritten'],
    reason:
      'policyCause is optional in every release and describes why policy raised the escalation; a release that predates a cause cannot name it, and the escalation itself is unchanged.',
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
