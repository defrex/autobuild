import { projectBuild, type DashboardModel } from '../packages/core/src/cli/dashboard/model'
import { parseConfig } from '../packages/core/src/config/load'
import type { Config } from '../packages/core/src/config/schema'
import type { AbEvent } from '../packages/core/src/events/catalog'
import { reduceBuild } from '../packages/core/src/kernel/reducer'
import type { BuildRecord } from '../packages/core/src/store/types'

/** The capture's completed build with an open post-completion escalation. */
export const DONE_ESCALATION_SLUG = 'cap-landed-node'
export const DONE_ESCALATION_QUESTION =
  'Integration result requires attention: verified 3f2a91c, merged 8be0d47. Missing or duplicate identities: cap-search.'

const REPO = 'acme/app'
const TICKET = { source: 'file', id: 'CAP-NODE', title: 'Search revamp' }
const AT = Date.parse('2026-07-15T11:40:00.000Z')

/** A short journal ending in a merge, then the post-landing audit's raise. */
function journal(): AbEvent[] {
  const writes: Array<[AbEvent['actor'], string, Record<string, unknown>]> = [
    [
      { kind: 'dispatcher' },
      'build.created',
      { ticket: TICKET, repo: REPO, baseBranch: 'main', kind: 'node' },
    ],
    [{ kind: 'dispatcher' }, 'build.completed', { outcome: 'merged' }],
    [
      { kind: 'kernel' },
      'escalation.raised',
      {
        id: 'esc_capture_audit',
        phase: 'verify:integration',
        source: 'agent',
        question: DONE_ESCALATION_QUESTION,
      },
    ],
  ]
  return writes.map(
    ([actor, type, payload], index) =>
      ({
        build: DONE_ESCALATION_SLUG,
        seq: index + 1,
        ts: new Date(AT + index * 60_000).toISOString(),
        actor,
        type,
        payload,
      }) as AbEvent,
  )
}

/** The model with one more row: a done build whose post-completion escalation
 * is still open, projected by the shared projection exactly as every live
 * dashboard does. It holds no slot, so the active count is unchanged. */
export function doneEscalationCapture(
  model: DashboardModel,
  config: Config = parseConfig('[tickets]\nsource = "file"\nreadyState = "ready"\n'),
): DashboardModel {
  const events = journal()
  const record: BuildRecord = {
    slug: DONE_ESCALATION_SLUG,
    repo: REPO,
    ticket: TICKET,
    createdAt: events[0]!.ts,
    updatedAt: events.at(-1)!.ts,
  }
  const row = projectBuild(record, reduceBuild(events), config, events)
  if (row === null) throw new Error('a done build with an open escalation must project a row')
  return {
    ...model,
    builds: [...model.builds.filter((build) => build.slug !== row.slug), row].sort((a, b) =>
      a.slug.localeCompare(b.slug),
    ),
  }
}
