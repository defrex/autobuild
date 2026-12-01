/** Integration-suite only for its CPU budget: the sweep performs no IO, but it
 * projects about 6k populated samples per reducer set onto every supported
 * release contract, which costs tens of seconds and would dominate the unit
 * suite. Fast targeted populated tests live in `compatibility.test.ts`. */
import { expect, test } from 'bun:test'
import { REDUCERS } from '../../kernel/reducer-registry'
import { CURRENT_REDUCER_VALUES, validateReducerValue } from '../reducer-value-validation'
import { populatedSamples, sweepReleasedValues } from '../../testing/released-value-coverage'
import { AUTOBUILD_VERSION } from './version'
import { reducerValueForClient } from './compatibility'
import { RELEASED_CLIENTS, releaseLine, supportedPublishedLines } from './released-clients'
import { RELEASED_REDUCER_VALUES } from './released-reducer-values'
import { RELEASED_VALUE_POLICY } from './released-value-policy'

// Measured at 51 s wall (50 s CPU) on a loaded developer machine; three times that.
const SWEEP_TIMEOUT_MS = 150_000
const scoped = Object.entries(REDUCERS)
  .filter(([, entry]) => 'scope' in entry.valueRead)
  .map(([name]) => name)

test(
  'populated values covering every union variant fit every supported release contract',
  () => {
    const supported = supportedPublishedLines(AUTOBUILD_VERSION, Date.now())
    const releases = RELEASED_CLIENTS.filter(
      (entry) => entry.contract && supported.includes(releaseLine(entry.version)),
    )
    const contracts = [...new Map(releases.map((entry) => [entry.contract!, entry])).values()]
    expect(contracts.length).toBeGreaterThan(0)
    const failures: string[] = []
    const exercised = new Set<string>()
    for (const release of contracts) {
      const contract = RELEASED_REDUCER_VALUES[release.contract!]!
      const identity = {
        version: release.version,
        projects: release.projects ?? false,
        catalogIdentity: release.catalogIdentity,
      }
      const reducers = scoped.filter((name) => Object.hasOwn(contract.versions, name))
      const sweep = sweepReleasedValues({
        current: CURRENT_REDUCER_VALUES,
        contract,
        release: release.version,
        reducers,
        policy: RELEASED_VALUE_POLICY,
        serve: (reducer, value) =>
          reducerValueForClient(identity, reducer, { version: 0, cursor: 0, value }).value,
      })
      failures.push(...sweep.failures)
      for (const site of sweep.exercised) exercised.add(site)
      for (const name of reducers) expect(sweep.samples.get(name), name).toBeGreaterThan(0)
    }
    expect(failures.join('\n')).toBe('')
    const declared = RELEASED_VALUE_POLICY.flatMap((entry) => entry.sites)
    expect(declared.filter((site) => !exercised.has(site))).toEqual([])
    for (const name of scoped)
      for (const sample of populatedSamples(
        CURRENT_REDUCER_VALUES,
        CURRENT_REDUCER_VALUES.roots[name]!.value,
      ))
        expect(validateReducerValue(name, sample), name).toBe(true)
  },
  SWEEP_TIMEOUT_MS,
)
