import { expect, test } from 'bun:test'
import { describeProvisionProgress, provisioningAbandonmentMessage } from './provisioning-progress'

test('teardown abandonment names the active stage and its elapsed time (#1400)', () => {
  const label = describeProvisionProgress({
    stage: 'system provisioning step',
    step: 'browser-deps',
  })
  expect(provisioningAbandonmentMessage({ label, since: 1_000 }, 181_000)).toBe(
    'provisioning abandoned at dispatcher teardown during system provisioning step browser-deps after 180s; the next supervisor adopts the open marker',
  )
  expect(
    provisioningAbandonmentMessage(
      { label: describeProvisionProgress({ stage: 'dependency install' }), since: 0 },
      1_499,
    ),
  ).toBe(
    'provisioning abandoned at dispatcher teardown during dependency install after 1s; the next supervisor adopts the open marker',
  )
  expect(provisioningAbandonmentMessage({ label: 'checkout', since: 5_000 }, 4_000)).toContain(
    'during checkout after 0s;',
  )
  expect(provisioningAbandonmentMessage(undefined, 0)).toBe(
    'provisioning abandoned at dispatcher teardown; the next supervisor adopts the open marker',
  )
})
