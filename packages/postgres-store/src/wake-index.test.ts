import { expect, test } from 'bun:test'
import { DISPATCH_FACTS_DDL, DISPATCH_FACTS_TRIGGER_VERSION } from './wake-index'

test('the generated wake-index DDL is pinned to its trigger version', () => {
  // `ensureDispatchFacts` leaves a database whose triggers are at this
  // version alone, so changing a generated list or a function without
  // bumping DISPATCH_FACTS_TRIGGER_VERSION would leave databases on the old
  // triggers. Bump the constant, then update this pin.
  const digest = new Bun.CryptoHasher('sha256').update(DISPATCH_FACTS_DDL).digest('hex')
  expect({ version: DISPATCH_FACTS_TRIGGER_VERSION, digest }).toEqual({
    version: 2,
    digest: '6febf93edf2ff4ca730b6338915768b0a4c64017cab744c8ab27c4f4623d3172',
  })
})
