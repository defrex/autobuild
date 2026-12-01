/** The guest runner's own record of its exit, written on the environment's
 * persistent filesystem just before the process exits. A provider that can
 * no longer read the command's final state (a stopped persistent sandbox)
 * reads this file instead, keyed by the execution instance. */
import { mkdirSync, renameSync, writeFileSync } from 'node:fs'
import { dirname } from 'node:path'

/** Guest environment variable naming the marker path for this execution. */
export const EXECUTION_EXIT_FILE_ENV = 'AB_EXECUTION_EXIT_FILE'

export function formatExecutionExit(instance: string, exitCode: number): string {
  return `${JSON.stringify({ instance, exitCode })}\n`
}

/** The recorded exit code for exactly this instance, or null when the text is
 * malformed, belongs to another instance, or carries no integer code. */
export function parseExecutionExit(text: string, instance: string): number | null {
  let value: unknown
  try {
    value = JSON.parse(text)
  } catch {
    return null
  }
  if (value === null || typeof value !== 'object') return null
  const record = value as { instance?: unknown; exitCode?: unknown }
  if (record.instance !== instance) return null
  return Number.isInteger(record.exitCode) ? (record.exitCode as number) : null
}

/** Atomically write the marker. Never throws: a failed marker write must not
 * change the runner's exit code. */
export function writeExecutionExitSync(path: string, instance: string, exitCode: number): void {
  try {
    mkdirSync(dirname(path), { recursive: true })
    const temporary = `${path}.${process.pid}.tmp`
    writeFileSync(temporary, formatExecutionExit(instance, exitCode))
    renameSync(temporary, path)
  } catch {
    /* best effort */
  }
}
