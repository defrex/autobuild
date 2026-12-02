import { expect, test } from 'bun:test'
import { abandonedPreparationDiagnostic, ticketPreparationReducer } from './ticket-preparation'
import type { RepositoryEvent, RepositoryEventWrite } from '../events/repository'
import { DISPATCHER } from '../events/envelope'

const ticket = { source: 'fake', id: 'T-1' }
function event(write: RepositoryEventWrite, seq: number): RepositoryEvent {
  return { ...write, seq, repo: 'repo', ts: '2026-10-28T00:00:00.000Z' } as RepositoryEvent
}
test('intent is not evidence of a claim; incremental recovery retains both failures and prunes terminal work', () => {
  const writes: RepositoryEventWrite[] = [
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt: 'prep', ticket, readyState: 'Ready', claimedState: 'Doing' },
    },
    { actor: DISPATCHER, type: 'ticket-preparation.claimed', payload: { attempt: 'prep', ticket } },
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.creation-selected',
      payload: { attempt: 'prep', ticket, slug: 'build' },
    },
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.failed',
      payload: {
        attempt: 'prep',
        ticket,
        stage: 'create-build',
        claimed: true,
        handback: 'Ready',
        error: 'creation offline',
      },
    },
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.recovery-failed',
      payload: {
        attempt: 'prep',
        ticket,
        error: 'readback offline',
        retryAt: '2026-10-28T00:00:30.000Z',
      },
    },
  ]
  const events = writes.map((write, index) => event(write, index + 1))
  expect(ticketPreparationReducer.reduce(events.slice(0, 1)).prep?.claimed).toBe(false)
  let acc = ticketPreparationReducer.initial()
  for (const fact of events) acc = ticketPreparationReducer.advance(acc, [fact])
  expect(ticketPreparationReducer.finish(acc)).toEqual(ticketPreparationReducer.reduce(events))
  expect(acc.prep).toMatchObject({
    claimed: true,
    slug: 'build',
    error: 'creation offline',
    recoveryError: 'readback offline',
  })
  acc = ticketPreparationReducer.advance(acc, [
    event(
      {
        actor: DISPATCHER,
        type: 'ticket-preparation.resolved',
        payload: { attempt: 'prep', ticket, outcome: 'owned' },
      },
      6,
    ),
  ])
  expect(acc).toEqual({})
  expect(ticketPreparationReducer.advance(acc, [events[4]!])).toEqual({})
  expect(ticketPreparationReducer.reduce(events).prep?.creationKey).toBeUndefined()
})

test('a keyed creation selection retains its creation key for recovery', () => {
  const writes: RepositoryEventWrite[] = [
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt: 'prep', ticket, readyState: 'Ready', claimedState: 'Doing' },
    },
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.creation-selected',
      payload: { attempt: 'prep', ticket, slug: 'build', creationKey: 'prep' },
    },
  ]
  const events = writes.map((write, index) => event(write, index + 1))
  expect(ticketPreparationReducer.reduce(events).prep).toMatchObject({
    slug: 'build',
    creationKey: 'prep',
  })
})

test('abandoned preparation diagnostic names the attempt, reason and claim certainty', () => {
  const confirmed = abandonedPreparationDiagnostic(
    { attempt: 'prep', ticket, claimed: true },
    'Ticket no longer exists; ticket unchanged.',
  )
  expect(confirmed).toContain('ticket T-1 (fake)')
  expect(confirmed).toContain('preparation prep abandoned')
  expect(confirmed).toContain('claim confirmed')
  expect(confirmed).toContain('Ticket no longer exists; ticket unchanged.')
  const unconfirmed = abandonedPreparationDiagnostic(
    { attempt: 'prep', ticket, claimed: false },
    'Claim outcome uncertain: ticket observed in state Doing',
  )
  expect(unconfirmed).toContain('ticket T-1 (fake)')
  expect(unconfirmed).toContain('preparation prep abandoned')
  expect(unconfirmed).toContain('claim unconfirmed (provider outcome unknown')
  expect(unconfirmed).toContain('ticket observed in state Doing')
  expect(unconfirmed).not.toContain('claim confirmed')
  expect(unconfirmed).not.toContain('claim applied')
  const unrecorded = abandonedPreparationDiagnostic({ attempt: 'prep', ticket })
  expect(unrecorded).toBe(
    'ticket T-1 (fake): preparation prep abandoned; claim certainty not recorded (provider outcome unknown); ticket unchanged — no reason recorded',
  )
  expect(unrecorded).not.toContain('claim confirmed')
})

test('a bounce records its missing parts and its hand-back report until resolution', () => {
  const writes: RepositoryEventWrite[] = [
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt: 'prep', ticket, readyState: 'Ready', claimedState: 'Doing' },
    },
    { actor: DISPATCHER, type: 'ticket-preparation.claimed', payload: { attempt: 'prep', ticket } },
    {
      actor: DISPATCHER,
      type: 'ticket-preparation.handback-selected',
      payload: {
        attempt: 'prep',
        ticket,
        state: 'Triage',
        missing: ["an '## Out of scope' heading"],
      },
    },
    {
      actor: DISPATCHER,
      type: 'ticket.handed-back',
      payload: {
        ticket,
        attempt: 'prep',
        cause: 'spec-bounce',
        state: 'Triage',
        role: 'triage',
        missing: ["an '## Out of scope' heading"],
      },
    },
  ]
  const events = writes.map((write, index) => event(write, index + 1))
  const held = ticketPreparationReducer.reduce(events).prep!
  expect(held.missing).toEqual(["an '## Out of scope' heading"])
  expect(held.reported).toBe(true)
  // A report for another attempt or a build leaves this attempt unreported.
  const before = ticketPreparationReducer.reduce(events.slice(0, 3)).prep!
  expect(before.reported).toBeUndefined()
  const resolved = ticketPreparationReducer.reduce([
    ...events,
    event(
      {
        actor: DISPATCHER,
        type: 'ticket-preparation.resolved',
        payload: { attempt: 'prep', ticket, outcome: 'bounced' },
      },
      5,
    ),
  ])
  expect(resolved).toEqual({})
})

test('a later intended for the same attempt supersedes a deferred claim', () => {
  const intended = (extra: Record<string, unknown>): RepositoryEventWrite =>
    ({
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt: 'prep', ticket, readyState: 'Ready', claimedState: 'Doing', ...extra },
    }) as RepositoryEventWrite
  const events = [
    intended({ claimDeferred: true, workDeadlineAt: '2026-12-02T01:00:00.000Z' }),
    intended({ workDeadlineAt: '2026-12-02T01:05:00.000Z' }),
    { actor: DISPATCHER, type: 'ticket-preparation.claimed', payload: { attempt: 'prep', ticket } },
  ].map((write, index) => event(write as RepositoryEventWrite, index + 1))
  expect(ticketPreparationReducer.reduce(events.slice(0, 1)).prep).toMatchObject({
    claimDeferred: true,
    claimed: false,
  })
  const prep = ticketPreparationReducer.reduce(events).prep
  expect(prep?.claimDeferred).toBeUndefined()
  expect(prep).toMatchObject({ workDeadlineAt: '2026-12-02T01:05:00.000Z', claimed: true })
})
