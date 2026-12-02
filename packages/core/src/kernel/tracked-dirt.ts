import { compilePathSelectors } from '../config/path-selectors'
import type { GeneratedEntry } from '../config/schema'
import type { Exec } from '../ports/workspace/git-worktree'

/**
 * Tracked worktree dirt: uncommitted changes to files Git tracks. Declared
 * `[[generated]]` outputs are disposable and discarded before a replay;
 * anything else is work that must reach an agent, never a silent discard.
 */

/** Paths with uncommitted tracked changes, sorted and unique. Both sides of a
 * staged rename or copy are included, so restoring them restores the pair. */
export async function listTrackedDirt(exec: Exec, cwd: string): Promise<string[]> {
  const result = await exec(['git', 'status', '--porcelain=v1', '-z', '--untracked-files=no'], {
    cwd,
  })
  if (result.exitCode !== 0) throw new Error(`git status failed: ${result.stderr || result.stdout}`)
  return parsePorcelainZ(result.stdout)
}

/** Parse `git status --porcelain=v1 -z` records. A rename or copy record is
 * followed by its source path as a separate NUL-terminated field. */
export function parsePorcelainZ(output: string): string[] {
  const fields = output.split('\0')
  const paths = new Set<string>()
  for (let index = 0; index < fields.length; index++) {
    const record = fields[index]!
    if (record.length < 4) continue
    const status = record.slice(0, 2)
    paths.add(record.slice(3))
    if (status.includes('R') || status.includes('C')) {
      const source = fields[++index]
      if (source) paths.add(source)
    }
  }
  return [...paths].sort()
}

export interface TrackedDirtClassification {
  /** Paths some `[[generated]]` selector owns. */
  generated: string[]
  /** Paths no declaration owns. */
  undeclared: string[]
}

export function classifyTrackedDirt(
  paths: readonly string[],
  declarations: readonly GeneratedEntry[],
): TrackedDirtClassification {
  const matches = compilePathSelectors(declarations.flatMap((entry) => entry.paths))
  const generated: string[] = []
  const undeclared: string[] = []
  for (const path of paths) (matches(path) ? generated : undeclared).push(path)
  return { generated, undeclared }
}

/** A bounded, human-readable path list: at most `limit`, then `(+N more)`. */
export function formatPathList(paths: readonly string[], limit = 20): string {
  const shown = paths.slice(0, limit).join(', ')
  return paths.length > limit ? `${shown} (+${paths.length - limit} more)` : shown
}

/** Reset `paths` to HEAD. A staged add absent from HEAD is only unstaged and
 * left untracked, never deleted. Throws unless the paths end clean. */
export async function restoreTrackedPaths(
  exec: Exec,
  cwd: string,
  paths: readonly string[],
): Promise<void> {
  if (paths.length === 0) return
  const git = async (args: string[], allowFailure = false) => {
    const result = await exec(['git', ...args], { cwd })
    if (result.exitCode !== 0 && !allowFailure)
      throw new Error(`git ${args.join(' ')} failed: ${result.stderr || result.stdout}`)
    return result
  }
  await git(['reset', '-q', 'HEAD', '--', ...paths])
  const present: string[] = []
  for (const path of paths)
    if ((await git(['cat-file', '-e', `HEAD:${path}`], true)).exitCode === 0) present.push(path)
  if (present.length > 0) await git(['checkout', '-q', 'HEAD', '--', ...present])
  const remaining = new Set(await listTrackedDirt(exec, cwd))
  const left = paths.filter((path) => remaining.has(path))
  if (left.length > 0) throw new Error(`could not restore tracked paths: ${formatPathList(left)}`)
}

/** Preparation found tracked changes outside `[[generated]]`; nothing was
 * discarded. `paths` are the undeclared paths. */
export class TrackedDirtRefusal extends Error {
  constructor(
    readonly prefix: string,
    readonly paths: readonly string[],
  ) {
    super(`${prefix}: uncommitted tracked changes outside [[generated]]: ${formatPathList(paths)}`)
    this.name = 'TrackedDirtRefusal'
  }
}

export type DirtyWorktreeOrigin =
  | { origin: 'setup'; command: string }
  | { origin: 'restack' }
  | { origin: 'reconcile' }

/** The `policy/dirty-worktree` escalation question. */
export function dirtyWorktreeQuestion(
  input: DirtyWorktreeOrigin & { paths: readonly string[] },
): string {
  const where =
    input.origin === 'setup'
      ? `[commands].setup ${JSON.stringify(input.command)} modified tracked files outside [[generated]]`
      : `${input.origin} preparation found uncommitted tracked changes outside [[generated]]`
  return (
    `${where}: ${formatPathList(input.paths)}. ` +
    'Autobuild never commits or discards them on its own. Answer with guidance or a bare retry ' +
    'to return the build to implement, which commits, reverts or regenerates them (or fixes ' +
    'setup or [[generated]]); a frozen preparation is superseded, or settled first with the ' +
    'changes set aside as a build artifact.'
  )
}

/** Artifact kind holding the binary patch of set-aside dirt. */
export const dirtyWorktreeArtifact = (escalation: string) => `dirty-worktree-${escalation}`
/** Deterministic observation id recording a set-aside. */
export const dirtyWorktreeSetAsideObservation = (escalation: string) =>
  `dirty-worktree:${escalation}:set-aside`

/** Split a `git diff` patch into its per-file sections, keyed by header. */
function patchSections(patch: string): Map<string, string> {
  const sections = new Map<string, string>()
  for (const section of patch.split(/^(?=diff --git )/m)) {
    if (!section.startsWith('diff --git ')) continue
    sections.set(section.slice(0, section.indexOf('\n') + 1 || section.length), section)
  }
  return sections
}

/**
 * The set-aside patch after a later capture: every file the current capture
 * shows takes its current section, and every file only the earlier capture
 * held keeps its earlier section, so no captured change is dropped.
 * Base85 binary hunks never start a line with `diff --git `.
 */
export function mergePatches(previous: string, current: string): string {
  const merged = patchSections(previous)
  for (const [header, section] of patchSections(current)) merged.set(header, section)
  return [...merged.values()].join('')
}

/** The recovery implement round's feedback: question, answer and, when the
 * dirt was set aside, how to get it back. */
export function dirtyWorktreeGuidance(input: {
  question: string
  /** The operator's guidance; absent for a bare retry. */
  answer?: string
  setAside?: string
}): string {
  const parts = [`Dirty tracked worktree: ${input.question}`]
  parts.push(
    input.answer === undefined ? 'Operator answer: retry.' : `Operator answer: ${input.answer}`,
  )
  if (input.setAside !== undefined)
    parts.push(
      `The changes were set aside before the kernel moved the workspace. Restore them with ` +
        `\`ab artifact download "$AB_BUILD" ${input.setAside} --output .ab/${input.setAside}.patch\` and ` +
        `\`git apply --binary --3way .ab/${input.setAside}.patch\`, then decide what to keep.`,
    )
  else parts.push('The changes are still in the worktree.')
  parts.push(
    'Commit, revert or regenerate each listed file, or fix [commands].setup or [[generated]] ' +
      'so setup stops modifying tracked files, then finish the round.',
  )
  return parts.join('\n\n')
}
