import { describe, expect, test } from 'bun:test'
import type { VerifyConfig } from '../config/schema'
import { cleanRestackIntentPolicy, resolveCleanRestackPolicy } from './clean-restack-policy'

const check = (afterCleanRestack?: boolean) => ({
  kind: 'check' as const,
  command: 'c',
  ...(afterCleanRestack === undefined ? {} : { afterCleanRestack }),
})
const verify = (
  afterCleanRestack: boolean | undefined,
  overrides: Record<string, boolean | undefined>,
): VerifyConfig => ({
  afterReconcile: true,
  ...(afterCleanRestack === undefined ? {} : { afterCleanRestack }),
  steps: Object.keys(overrides),
  stepConfigs: Object.fromEntries(
    Object.entries(overrides).map(([step, value]) => [step, check(value)]),
  ),
})

describe('resolveCleanRestackPolicy', () => {
  test('omitted or all-false configuration freezes nothing', () => {
    expect(resolveCleanRestackPolicy(verify(undefined, { lint: undefined }))).toBeUndefined()
    expect(resolveCleanRestackPolicy(verify(false, { lint: undefined }))).toBeUndefined()
    expect(resolveCleanRestackPolicy(verify(true, { lint: false }))).toBeUndefined()
  })

  test('step overrides win in either direction, in step order, naming their source', () => {
    expect(
      resolveCleanRestackPolicy(verify(undefined, { lint: true, unit: undefined, docs: false })),
    ).toEqual({
      steps: [
        { step: 'lint', enabled: true, source: 'verify.lint.afterCleanRestack' },
        { step: 'unit', enabled: false, source: 'verify.afterCleanRestack' },
        { step: 'docs', enabled: false, source: 'verify.docs.afterCleanRestack' },
      ],
    })
    expect(resolveCleanRestackPolicy(verify(true, { lint: undefined, docs: false }))).toEqual({
      steps: [
        { step: 'lint', enabled: true, source: 'verify.afterCleanRestack' },
        { step: 'docs', enabled: false, source: 'verify.docs.afterCleanRestack' },
      ],
    })
  })
})

test('only a root-targeting leaf awaiting landing freezes a policy', () => {
  const config = verify(undefined, { lint: true })
  const leaf = { kind: 'work' as const }
  expect(cleanRestackIntentPolicy(leaf, 'awaiting-landing', config)).toEqual({
    steps: [{ step: 'lint', enabled: true, source: 'verify.lint.afterCleanRestack' }],
  })
  expect(cleanRestackIntentPolicy({}, 'awaiting-landing', config)).toBeDefined()
  for (const trigger of ['verify-entry', 'wait-resume'] as const)
    expect(cleanRestackIntentPolicy(leaf, trigger, config)).toBeUndefined()
  const target = { ticket: { source: 'file', id: 'NODE' }, build: 'node' }
  expect(cleanRestackIntentPolicy({ ...leaf, target }, 'awaiting-landing', config)).toBeUndefined()
  expect(cleanRestackIntentPolicy({ kind: 'node' }, 'awaiting-landing', config)).toBeUndefined()
})
