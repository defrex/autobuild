import { describe, expect, test } from 'bun:test'
import type { PluginFactoryContext } from '../../plugins/manifest'
import { PluginRegistry } from '../../plugins/registry'
import {
  budgetedFetch,
  InvocationDeadlineError,
  invocationSignal,
} from '../../processes/invocation-budget'
import { cancelCooperativePluginCall, stallingFetch } from '../../testing/invocation-budget'
import { FakeTicketSource } from './fake'
import { createTicketSource } from './create'

describe('createTicketSource — plugin cancellation contract', () => {
  test('a cooperative plugin ticket source is cancelled through the host fetch and invocation signal', async () => {
    let received: PluginFactoryContext | undefined
    const registry = new PluginRegistry()
    registry.register({
      name: 'acme-tracker',
      apiVersion: '^1.12.0',
      ticketSources: {
        jira: (context) => {
          received = context
          return new FakeTicketSource()
        },
      },
    })
    const { base, signals } = stallingFetch()
    await createTicketSource(
      { source: 'jira', readyState: 'Open' },
      {},
      '/repo',
      undefined,
      registry,
      {
        fetchFn: budgetedFetch(base),
        invocationSignal,
      },
    )
    const observed = await cancelCooperativePluginCall(received!, signals)
    expect(observed.error).toBeInstanceOf(InvocationDeadlineError)
    expect(observed.requestSignal?.aborted).toBe(true)
    expect(observed.seen).toBe(observed.requestSignal)
  })
})
