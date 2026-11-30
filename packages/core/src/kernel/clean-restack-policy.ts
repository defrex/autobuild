import type { VerifyConfig } from '../config/schema'
import type { CleanRestackPolicy } from '../events/payloads'

/**
 * Resolve the clean-restack verify policy (SPEC §16 "Clean-restack
 * verification policy") from configuration, in step order: a step's
 * `afterCleanRestack` override wins in either direction over
 * `[verify].afterCleanRestack`, and omission everywhere means false.
 * Undefined when no step is enabled, so the restack intent carries nothing
 * and existing event streams stay byte-identical.
 */
export function resolveCleanRestackPolicy(
  verify: Pick<VerifyConfig, 'steps' | 'stepConfigs' | 'afterCleanRestack'>,
): CleanRestackPolicy | undefined {
  const steps = verify.steps.map((step) => {
    const override = verify.stepConfigs[step]?.afterCleanRestack
    return {
      step,
      enabled: override ?? verify.afterCleanRestack ?? false,
      source:
        override === undefined ? 'verify.afterCleanRestack' : `verify.${step}.afterCleanRestack`,
    }
  })
  return steps.some((s) => s.enabled) ? { steps } : undefined
}
