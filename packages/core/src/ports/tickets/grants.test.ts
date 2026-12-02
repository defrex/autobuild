import { expect, test } from 'bun:test'
import {
  budgetedFetch,
  InvocationDeadlineError,
  withInvocationSignal,
} from '../../processes/invocation-budget'
import { stallingFetch } from '../../testing/invocation-budget'
import { issueTicketGrant } from './grants'
import { delegateCredential } from '../../store/remote/credentials'
import { STORE_CALLER_HEADER, withStoreCaller } from '../../store/caller-attribution'

test('a ticket grant issued through the bounded host fetch is cancelled at the work deadline', async () => {
  const { base, signals } = stallingFetch()
  const work = new AbortController()
  const issuing = withInvocationSignal(work.signal, () =>
    issueTicketGrant(
      'https://tickets.example.test',
      'project-token',
      'https://github.com/acme/app',
      'host-harvest-inst_1',
      'runner',
      budgetedFetch(base),
    ),
  )
  work.abort(new InvocationDeadlineError('work'))
  await expect(issuing).rejects.toBeInstanceOf(InvocationDeadlineError)
  expect(signals[0]?.aborted).toBe(true)
})

test('grant and credential delegation requests carry the ambient caller', async () => {
  const sent: (string | null)[] = []
  const fetchFn = (async (_input: unknown, init?: RequestInit) => {
    sent.push(new Headers(init?.headers).get(STORE_CALLER_HEADER))
    return Response.json(
      sent.length === 1
        ? { token: 'abt_x', expiresAt: '2026-01-01T00:00:00.000Z' }
        : { token: 'delegated' },
    )
  }) as unknown as typeof fetch
  await withStoreCaller({ kind: 'dispatcher', run: 'r1', stage: 'intake' }, async () => {
    await issueTicketGrant('https://t.test', 'tok', 'repo', 'exec', 'runner', fetchFn).catch(
      () => undefined,
    )
    await delegateCredential(
      'https://s.test',
      'tok',
      { kind: 'build-runner', id: 'b' } as Parameters<typeof delegateCredential>[2],
      fetchFn,
    )
  })
  expect(sent).toEqual([
    'kind=dispatcher;run=r1;stage=intake',
    'kind=dispatcher;run=r1;stage=intake',
  ])
})
