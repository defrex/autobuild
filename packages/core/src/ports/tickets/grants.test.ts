import { expect, test } from 'bun:test'
import {
  budgetedFetch,
  InvocationDeadlineError,
  withInvocationSignal,
} from '../../processes/invocation-budget'
import { stallingFetch } from '../../testing/invocation-budget'
import { issueTicketGrant } from './grants'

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
