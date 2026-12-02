/**
 * Rendering and reading of janitor visit breakdowns (#1481). Pure: no
 * runtime imports beyond the schemas, so status renderers can use it.
 */
import {
  janitorVisitsArtifactSchema,
  type JanitorCallKind,
  type JanitorCalls,
  type JanitorPassRecord,
  type JanitorVisitSample,
} from '../events/repository'
import { JANITOR_VISITS_ARTIFACT } from '../store/retention'
import type { BuildStore } from '../store/types'

const seconds = (ms: number) => `${(ms / 1000).toFixed(1)}s`

function callsText(calls: JanitorCalls): string {
  return (Object.entries(calls) as [JanitorCallKind, number][])
    .filter(([, count]) => count > 0)
    .map(([kind, count]) => `${kind} ${count}`)
    .join(', ')
}

const byMs = <T extends { ms: number }>(entries: readonly T[]) =>
  [...entries].sort((a, b) => b.ms - a.ms)

/** The dispatch log's `janitor:` summary, for example
 * `4 visits 131.4s — PR check 62.0s ×4 (forge 18, store 22; changed 1) · target distance 40.1s ×3 (git 9)`. */
export function formatJanitorPass(record: JanitorPassRecord): string {
  const head = `${record.visits} ${record.visits === 1 ? 'visit' : 'visits'} ${seconds(record.ms)}${record.failed ? ` (${record.failed} failed)` : ''}`
  const ops = byMs(record.operations).map((entry) => {
    const detail = [
      callsText(entry.calls),
      ...(entry.changed > 0 ? [`changed ${entry.changed}`] : []),
    ].filter((part) => part.length > 0)
    return `${entry.op} ${seconds(entry.ms)} ×${entry.visits}${detail.length > 0 ? ` (${detail.join('; ')})` : ''}`
  })
  return ops.length === 0 ? head : `${head} — ${ops.join(' · ')}`
}

/** One build's visit, for example
 * `2026-12-02T10:00:00.000Z 31.2s — PR check 18.4s (forge 6, store 4; changed) · build read 2.1s (store 2)`. */
export function formatJanitorVisit(sample: JanitorVisitSample): string {
  const ops = byMs(sample.operations).map((entry) => {
    const detail = [callsText(entry.calls), ...(entry.changed ? ['changed'] : [])].filter(
      (part) => part.length > 0,
    )
    return `${entry.op} ${seconds(entry.ms)}${detail.length > 0 ? ` (${detail.join('; ')})` : ''}`
  })
  return `${sample.at} ${seconds(sample.ms)}${ops.length > 0 ? ` — ${ops.join(' · ')}` : ''}${sample.failed ? ' failed' : ''}`
}

/** A build's newest janitor visit samples, newest first: one listing of the
 * retention-bounded kind and at most `limit` reads. Never throws; any
 * failure (an older server, a build-scoped store) reads as undefined. */
export async function readJanitorVisitSamples(
  store: Pick<BuildStore, 'listRepoArtifacts' | 'getRepoArtifact'>,
  repo: string,
  slug: string,
  limit = 5,
): Promise<JanitorVisitSample[] | undefined> {
  try {
    const metas = (await store.listRepoArtifacts(repo, JANITOR_VISITS_ARTIFACT))
      .filter((meta) => {
        const builds = meta.metadata.builds
        return Array.isArray(builds) && builds.includes(slug)
      })
      .sort((a, b) => b.revision - a.revision)
    const samples: JanitorVisitSample[] = []
    for (const meta of metas.slice(0, limit)) {
      const artifact = await store.getRepoArtifact(repo, JANITOR_VISITS_ARTIFACT, meta.revision)
      if (artifact === null) continue
      let parsed: ReturnType<typeof janitorVisitsArtifactSchema.safeParse>
      try {
        parsed = janitorVisitsArtifactSchema.safeParse(
          JSON.parse(new TextDecoder().decode(artifact.content)),
        )
      } catch {
        continue
      }
      if (!parsed.success) continue
      for (const visit of parsed.data.visits) if (visit.slug === slug) samples.push(visit)
      if (samples.length >= limit) break
    }
    return samples.slice(0, limit)
  } catch {
    return undefined
  }
}
