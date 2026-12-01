import { expect, test } from 'bun:test'
import {
  classifyInfrastructureFailure,
  normalizeInfrastructureError,
} from '../../processes/infrastructure-failure-budget'
import {
  attributeRecoveryStep,
  isRecoveryDeferred,
  recoveryStepOf,
  WorkspaceRecoveryDeferred,
  WorkspaceRecoveryStepError,
} from './recovery-step'

test('the step is found through a cause chain, and a cyclic chain terminates', () => {
  const inner = new WorkspaceRecoveryStepError('resume', new Error('cold start'))
  expect(recoveryStepOf(new Error('cleanup unknown', { cause: inner }))).toBe('resume')

  const cyclic = new Error('a')
  ;(cyclic as { cause?: unknown }).cause = new Error('b', { cause: cyclic })
  expect(recoveryStepOf(cyclic)).toBeUndefined()
  expect(isRecoveryDeferred(cyclic)).toBe(false)

  const deferred = new WorkspaceRecoveryDeferred('cleanup', { remainingMs: 5 })
  expect(isRecoveryDeferred(new Error('retryable', { cause: deferred }))).toBe(true)
})

test('attribution keeps an inner step and wraps a plain error', () => {
  const resume = new WorkspaceRecoveryStepError('resume', new Error('slow'))
  expect(attributeRecoveryStep('preserve', resume)).toBe(resume)
  const wrapped = attributeRecoveryStep('cleanup', new Error('delete denied'))
  expect(recoveryStepOf(wrapped)).toBe('cleanup')
  expect(normalizeInfrastructureError(wrapped)).toBe(
    'workspace recovery step "cleanup" failed: delete denied',
  )
})

test('recovery timeout messages classify as timeouts, not provider limits', () => {
  const resume = new WorkspaceRecoveryStepError(
    'resume',
    new Error('resume of sandbox autobuild-app exceeded its 120000 ms recovery timeout'),
  )
  const deferred = new WorkspaceRecoveryDeferred('preserve', { remainingMs: 12 })
  for (const error of [resume, deferred])
    expect(classifyInfrastructureFailure(normalizeInfrastructureError(error), true)).toBe('timeout')
})
