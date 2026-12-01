/**
 * The `done` builds with an open escalation that operator surfaces list
 * beside the open builds (SPEC §7.7 `doneEscalations`, §14).
 *
 * One `doneEscalations` rollup read, then `getBuild` and the saved build facts
 * per listed build: bounded by escalated done builds, never by history. Each
 * candidate is confirmed against its reduced state, so the row and attention
 * text always come from the build reducer. Call it inside an existing
 * operator view pass; it opens none of its own.
 */
import { openOnDone } from '../kernel/done-escalations'
import type { RepoViewStore } from '../processes/repo-view'
import { readDoneEscalations, type CurrentBuildFacts } from '../store/reduced-reads'
import type { BuildRecord } from '../store/types'

export interface DoneEscalatedBuild {
  record: BuildRecord
  facts: CurrentBuildFacts
}

/** Escalated done builds of `repo`, by slug, skipping `skip` (builds the
 * caller already read as open). */
export async function doneEscalatedBuilds(
  view: RepoViewStore,
  repo: string,
  skip: ReadonlySet<string> = new Set(),
): Promise<DoneEscalatedBuild[]> {
  const listed = await readDoneEscalations(view, repo)
  const builds: DoneEscalatedBuild[] = []
  for (const { slug } of listed.builds) {
    if (skip.has(slug)) continue
    const record = await view.getBuild(slug)
    if (record === null || record.repo !== repo) continue
    const facts = await view.buildFacts(slug)
    if (openOnDone(facts.state)) builds.push({ record, facts })
  }
  return builds
}
