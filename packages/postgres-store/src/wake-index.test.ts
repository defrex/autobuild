import { expect, test } from 'bun:test'
import { DISPATCH_FACTS_DDL, DISPATCH_FACTS_TRIGGER_VERSION } from './wake-index'

test('the generated wake-index DDL is pinned to its trigger version', () => {
  // `ensureDispatchFacts` leaves a database whose triggers are at this
  // version alone, so changing a generated list or a function without
  // bumping DISPATCH_FACTS_TRIGGER_VERSION would leave databases on the old
  // triggers. Bump the constant, then update this pin.
  const digest = new Bun.CryptoHasher('sha256').update(DISPATCH_FACTS_DDL).digest('hex')
  expect({ version: DISPATCH_FACTS_TRIGGER_VERSION, digest }).toEqual({
    version: 1,
    digest: 'cfaa8bc6b6227148b839686de2fed196bae575f75a58bde13ec432e9e768faa5',
  })
})
