/**
 * Diagnosis for a deterministic verify check that died from a signal.
 *
 * Several builds' agents and verify commands share one host, so a name or
 * pattern kill (`pkill -f …`) run by another session can terminate this
 * build's check. The victim's exit looks like any failure, so its report
 * records which signal ended the command and whether the runner's own
 * shutdown was in effect at that moment.
 *
 * Death by signal is read from the exit status with the shell convention
 * 128+N: `sh -c` reports a signal-killed child (or grandchild, through a
 * package-script runner) that way, and Bun's `proc.exited` does the same for
 * the direct child.
 */
import { constants } from 'node:os'

const SIGNAL_NAMES: ReadonlyMap<number, string> = new Map(
  Object.entries(constants.signals).map(([name, number]) => [number, name]),
)

/** The signal name for a 128+N exit status, or undefined for any other. */
export function signalFromExitStatus(exitCode: number): string | undefined {
  if (exitCode <= 128 || exitCode > 192) return undefined
  return SIGNAL_NAMES.get(exitCode - 128)
}

export type CheckTermination = {
  readonly metadata: { readonly signal: string; readonly runnerShutdown: boolean }
  /** First line of the report, explaining who stopped the check. */
  readonly line: string
}

/** Report annotation for a signal-killed check, or undefined for a normal exit. */
export function describeCheckTermination(
  exitCode: number,
  runnerShutdown: boolean,
): CheckTermination | undefined {
  const signal = signalFromExitStatus(exitCode)
  if (signal === undefined) return undefined
  const line = runnerShutdown
    ? `terminated by ${signal} (exit ${exitCode}) during the runner's own shutdown: an orderly stop, not a failure and not counted; the step reruns after relaunch.`
    : `terminated by ${signal} (exit ${exitCode}) while the runner's own shutdown was not in effect, so another process sent the signal. Rerun the check before changing code.`
  return { metadata: { signal, runnerShutdown }, line }
}
