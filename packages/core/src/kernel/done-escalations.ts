/**
 * `doneEscalations`, a rollup (SPEC §7.7): every `done` build with an open
 * escalation, the post-completion escalations operator surfaces list until an
 * operator acknowledges them. A build that completed by abort or discard
 * cleanup (outcome `abandoned` or `discarded`) is never listed: the abort or
 * discard already disposed of the questions open when it was requested.
 *
 * - `doneEscalationEntry` is the build-scope reducer it reads: the build's
 *   kind, its latest terminal fact and outcome, and its open escalation ids.
 *   It mirrors
 *   exactly the build reducer's open-escalation rules (`kernel/reducer.ts`):
 *   raises, deferrals, janitor escalations and ticket waits open; answers,
 *   wait ends, janitor recovery, `wait-unresolvable` and verify supersession
 *   close. A tiny reducer of its own keeps the rollup's version independent of
 *   the build reducer's frequent revisions, so a `build` revision never
 *   re-reduces every finished build in every project.
 * - The accumulator holds only the listed builds; nothing expires.
 * - No key or read-time arguments: one key per repository.
 *
 * Surfaces confirm each listed build against its reduced state
 * (`openOnDone`), so the rollup is a bounded index and row text always comes
 * from the build reducer.
 *
 * Pure and browser-safe.
 */
import { z } from 'zod'
import type { AbEvent } from '../events/catalog'
import type { BuildOutcome } from '../ontology'
import { defineReducer } from './incremental'
import { reducerVersion } from './reducer-identity'
import type { RollupDefinition } from './rollup'
import { verifyMemberKey } from './verify-stage-state'

/** Completion outcomes that dispose of a build's open questions: abort and
 * discard cleanup. */
function disposed(outcome: string | undefined): boolean {
  return outcome === 'abandoned' || outcome === 'discarded'
}

/** A `done` build, not completed by abort or discard cleanup, with an open
 * escalation: the one predicate every operator surface and the shared
 * projection use. */
export function openOnDone(state: {
  status: string
  outcome?: string | undefined
  openEscalations: readonly unknown[]
}): boolean {
  return state.status === 'done' && !disposed(state.outcome) && state.openEscalations.length > 0
}

export type DoneEscalationKind = 'work' | 'node'

/** One build's entry: `open` lists its open escalation ids in raise order,
 * exactly the build reducer's `openEscalations` ids. */
export interface DoneEscalationEntry {
  kind: DoneEscalationKind
  terminal?: 'done' | 'aborted'
  /** The latest `build.completed` outcome. */
  outcome?: BuildOutcome
  open: string[]
}

interface OpenEntry {
  id: string
  session?: string
  janitor?: true
  wait?: string
}

interface EntryAcc {
  kind: DoneEscalationKind
  terminal?: 'done' | 'aborted'
  outcome?: BuildOutcome
  /** Insertion-ordered, like the reducer's map: a re-raise keeps its place. */
  open: OpenEntry[]
  /** The latest agent `wait.requested`, and whether it was answered. */
  waitRequest?: { id: string; session: string; settled?: true }
  /** The latest entered ticket wait. */
  wait?: { id: string; escalation: string; ended?: true }
  /** The verify-stage slice supersession reads (`advanceVerifyStage`). */
  members: Record<string, true>
  owners: Record<string, string>
  completed: Record<string, true>
  cancelled: Record<string, true>
}

function setOpen(acc: EntryAcc, entry: OpenEntry): void {
  const at = acc.open.findIndex((open) => open.id === entry.id)
  if (at >= 0) acc.open[at] = entry
  else acc.open.push(entry)
}

function closeOpen(acc: EntryAcc, id: string): OpenEntry | undefined {
  const at = acc.open.findIndex((open) => open.id === id)
  if (at < 0) return undefined
  return acc.open.splice(at, 1)[0]
}

function superseded(acc: EntryAcc, session: string | undefined): boolean {
  const key = session === undefined ? undefined : acc.owners[session]
  return key !== undefined && acc.cancelled[key] === true
}

/** The slice of `advanceVerifyStage` that decides verify supersession. */
function advanceVerify(acc: EntryAcc, event: AbEvent): void {
  switch (event.type) {
    case 'verify.started':
      acc.members[verifyMemberKey(event.payload.step, event.payload.attempt)] = true
      break
    case 'session.started': {
      const { phase, round, session } = event.payload
      if (phase?.startsWith('verify:') && round !== undefined) {
        const key = verifyMemberKey(phase.slice(7), round)
        if (acc.members[key]) acc.owners[session] = key
      }
      break
    }
    case 'verify.completed': {
      const key = verifyMemberKey(event.payload.step, event.payload.attempt)
      if (!acc.cancelled[key]) acc.completed[key] = true
      break
    }
    case 'verify.cancelled': {
      const key = verifyMemberKey(event.payload.step, event.payload.attempt)
      if (!acc.completed[key]) acc.cancelled[key] = true
      break
    }
  }
}

export const doneEscalationEntryReducer = defineReducer<EntryAcc, AbEvent, DoneEscalationEntry>({
  identity: 'doneEscalationEntry',
  initial: () => ({
    kind: 'work',
    open: [],
    members: {},
    owners: {},
    completed: {},
    cancelled: {},
  }),
  fold(acc, events) {
    for (const event of events) {
      // The reducer's order: janitor recovery, then the verify stage and its
      // supersession, then the event's own case.
      if (event.type === 'build.janitor-recovered') acc.open = acc.open.filter((e) => !e.janitor)
      advanceVerify(acc, event)
      if (event.type === 'verify.cancelled')
        acc.open = acc.open.filter((open) => !superseded(acc, open.session))
      switch (event.type) {
        case 'build.created':
          acc.kind = event.payload.kind ?? 'work'
          break
        // Terminal, latest wins: an in-order overwrite, cleared by nothing.
        case 'build.completed':
          acc.terminal = 'done'
          acc.outcome = event.payload.outcome
          break
        case 'build.aborted':
          acc.terminal = 'aborted'
          break
        case 'phase.deferral-escalated':
          setOpen(acc, { id: event.payload.id })
          break
        case 'wait.requested':
          if (event.actor.kind !== 'agent') break
          acc.waitRequest = { id: event.payload.id, session: event.actor.session }
          break
        case 'wait.refused':
          if (acc.waitRequest?.id === event.payload.id && !acc.waitRequest.settled)
            acc.waitRequest.settled = true
          break
        case 'wait.entered': {
          const request = acc.waitRequest
          if (request?.id !== event.payload.id || request.settled) break
          request.settled = true
          acc.wait = { id: request.id, escalation: event.payload.escalation }
          setOpen(acc, { id: event.payload.escalation, session: request.session, wait: request.id })
          break
        }
        case 'wait.ended': {
          const wait = acc.wait
          if (wait?.id !== event.payload.id || wait.ended) break
          wait.ended = true
          closeOpen(acc, wait.escalation)
          break
        }
        case 'build.janitor-escalated':
          if (!acc.open.some((open) => open.id === event.payload.id))
            acc.open.push({ id: event.payload.id, janitor: true })
          break
        case 'escalation.raised': {
          const entry: OpenEntry = {
            id: event.payload.id,
            ...(event.actor.kind === 'agent' ? { session: event.actor.session } : {}),
          }
          const wait = acc.wait
          if (
            event.payload.source === 'policy' &&
            event.payload.policyCause === 'wait-unresolvable' &&
            wait !== undefined &&
            !wait.ended &&
            acc.open.some((open) => open.id === wait.escalation)
          ) {
            wait.ended = true
            closeOpen(acc, wait.escalation)
            entry.wait = wait.id
          }
          if (!superseded(acc, entry.session)) setOpen(acc, entry)
          break
        }
        case 'escalation.answered': {
          const open = closeOpen(acc, event.payload.id)
          if (open?.wait !== undefined && acc.wait?.id === open.wait) acc.wait.ended = true
          break
        }
      }
    }
  },
  finish: (acc) => ({
    kind: acc.kind,
    ...(acc.terminal !== undefined ? { terminal: acc.terminal } : {}),
    ...(acc.outcome !== undefined ? { outcome: acc.outcome } : {}),
    open: acc.open.map((open) => open.id),
  }),
})

const position = z.string().regex(/^(0|[1-9][0-9]*)$/)
const entrySchema = z.object({ slug: z.string().min(1), kind: z.enum(['work', 'node']) }).strict()
export type DoneEscalatedBuild = z.infer<typeof entrySchema>
export type DoneEscalationsContribution = DoneEscalatedBuild

const accSchema = z.object({ builds: z.record(z.string().min(1), entrySchema) }).strict()
export type DoneEscalationsAcc = z.infer<typeof accSchema>

const valueSchema = z.object({ position, builds: z.array(entrySchema) }).strict()
export interface DoneEscalationsValue {
  /** The repository change position the answer reflects. */
  position: string
  /** Every `done` build with an open escalation, by slug. */
  builds: DoneEscalatedBuild[]
}

const noArgs = z.object({}).strict()
type NoArgs = z.infer<typeof noArgs>

const order = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0)

export const doneEscalationsRollup: RollupDefinition<
  NoArgs,
  NoArgs,
  DoneEscalationsAcc,
  DoneEscalationsContribution,
  DoneEscalationsValue
> = {
  identity: 'doneEscalations',
  version: reducerVersion('doneEscalations', [doneEscalationEntryReducer]),
  buildReducer: 'doneEscalationEntry',
  args: noArgs,
  read: noArgs,
  accSchema,
  contributionSchema: entrySchema,
  valueSchema,
  initial: () => ({ builds: {} }),
  contribute(value, _args, _now, slug) {
    const entry = value as DoneEscalationEntry
    return openOnDone({
      status: entry.terminal ?? 'live',
      outcome: entry.outcome,
      openEscalations: entry.open,
    })
      ? { slug, kind: entry.kind }
      : null
  },
  add(acc, contribution) {
    acc.builds[contribution.slug] = { ...contribution }
  },
  subtract(acc, contribution) {
    delete acc.builds[contribution.slug]
  },
  expired: () => false,
  prune: () => false,
  finish: (acc, _read, _now, at) => ({
    position: at,
    builds: Object.values(acc.builds)
      .map((entry) => ({ ...entry }))
      .sort((a, b) => order(a.slug, b.slug)),
  }),
}
