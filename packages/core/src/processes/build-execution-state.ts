import { normalizeEffectiveConfigArtifact } from '../config/effective-artifact'
import type { Config } from '../config/schema'
import { configSchema } from '../config/schema'
import { BUILD_OWNED_CONFIG_PATHS } from '../config/live'
import { isPipelineSourceRef, type PipelineSourceMeta } from '../config/pipeline-source'
import type { AbEvent } from '../events/catalog'
import { defineReducer } from '../kernel/incremental'
import type { Artifact, ArtifactInput, BuildStore } from '../store/types'

export const BUILD_EFFECTIVE_CONFIG_ARTIFACT = 'build-runner-effective-config'
export const BUILD_RUNNER_DIAGNOSTIC_ARTIFACT = 'build-runner-diagnostic'

export type BuildRunnerDiagnosticOutcome = 'lease-held' | 'setup-failed' | 'failed'

export interface BuildRunnerDiagnostic {
  instance: string
  outcome: BuildRunnerDiagnosticOutcome
  error: string
}

/** JSON form of the normalized config's strict declarative input shape. */
export function effectiveBuildConfigContent(config: Config): string {
  const { verify, finalize, profiles, hooks, ...root } = config
  return JSON.stringify({
    ...root,
    // Omitted when empty so repositories without profiles or hooks keep
    // byte-identical artifacts that an older client's strict root parse still accepts.
    ...(hooks !== undefined && Object.keys(hooks).length > 0 ? { hooks } : {}),
    ...(profiles !== undefined && Object.keys(profiles).length > 0 ? { profiles } : {}),
    verify: {
      steps: verify.stages ?? verify.steps,
      afterReconcile: verify.afterReconcile,
      // Omitted when unset so existing configuration identity stays byte-identical.
      ...(verify.afterCleanRestack !== undefined
        ? { afterCleanRestack: verify.afterCleanRestack }
        : {}),
      ...verify.stepConfigs,
    },
    finalize: { steps: finalize.steps, ...finalize.stepConfigs },
  })
}

export function parseEffectiveBuildConfig(artifact: Artifact): Config {
  let value: unknown
  try {
    value = JSON.parse(new TextDecoder().decode(artifact.content))
  } catch (error) {
    throw new Error(
      `invalid ${BUILD_EFFECTIVE_CONFIG_ARTIFACT} JSON: ${
        error instanceof Error ? error.message : String(error)
      }`,
    )
  }
  const result = configSchema.safeParse(normalizeEffectiveConfigArtifact(value))
  if (!result.success) {
    throw new Error(
      `invalid ${BUILD_EFFECTIVE_CONFIG_ARTIFACT}: ${result.error.issues
        .map((issue) => `${issue.path.join('.') || '(root)'}: ${issue.message}`)
        .join('; ')}`,
    )
  }
  return result.data
}

/** The latest deposited pipeline exists but cannot be parsed. */
export class EffectivePipelineUnreadable extends Error {
  constructor(
    readonly revision: number,
    cause: unknown,
  ) {
    super(cause instanceof Error ? cause.message : String(cause))
    this.name = 'EffectivePipelineUnreadable'
  }
}

/** The dispatcher's first pipeline read: the latest deposited
 * `build-runner-effective-config`, parsed. `null` when none is deposited (the
 * dispatcher then decides with its deployment config); throws when the read
 * fails, or `EffectivePipelineUnreadable` when the deposit does not parse.
 * `ab build status` uses the same definition of readable. */
export async function readEffectivePipeline(
  store: Pick<BuildStore, 'getArtifact'>,
  slug: string,
): Promise<{ config: Config; revision: number } | null> {
  const artifact = await store.getArtifact(slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
  if (artifact === null) return null
  try {
    return { config: parseEffectiveBuildConfig(artifact), revision: artifact.meta.revision }
  } catch (error) {
    throw new EffectivePipelineUnreadable(artifact.meta.revision, error)
  }
}

/** Read the artifact metadata's revision + pipeline-source projection. Old
 * deposits (and externally written ones) carry no `pipelineSource`; status and
 * the dashboard render that as "unknown (pre-pin)" instead of guessing. */
export function parseBuildConfigMetadata(artifact: Artifact): {
  revision?: number
  pipelineSource?: PipelineSourceMeta
} {
  const metadata = artifact.meta.metadata
  const revision = metadata.revision
  const raw = metadata.pipelineSource
  let pipelineSource: PipelineSourceMeta | undefined
  if (typeof raw === 'object' && raw !== null) {
    const value = raw as Record<string, unknown>
    if (isPipelineSourceRef(value.ref)) {
      pipelineSource = {
        ref: value.ref,
        ...(typeof value.commit === 'string' ? { commit: value.commit } : {}),
      }
    }
  }
  return {
    ...(typeof revision === 'number' ? { revision } : {}),
    ...(pipelineSource !== undefined ? { pipelineSource } : {}),
  }
}

/** Compare only build-owned sections, independently of live deployment settings. */
export function buildOwnedSectionsDiffer(a: Config, b: Config): boolean {
  return BUILD_OWNED_CONFIG_PATHS.some(
    (path) => JSON.stringify(a[path]) !== JSON.stringify(b[path]),
  )
}

export interface OpenWorkspaceLocation {
  ref: string
  path: string
  branch: string
}

/** Latest workspace location not followed by release. Historical events use
 * the provider ref as the path compatibility fallback. */
export const openWorkspaceReducer = defineReducer<
  { open: OpenWorkspaceLocation | null },
  AbEvent,
  OpenWorkspaceLocation | null
>({
  identity: 'openWorkspace',
  initial: () => ({ open: null }),
  fold(acc, events) {
    for (const event of events) {
      if (event.type === 'workspace.provisioned') {
        acc.open = {
          ref: event.payload.ref,
          path: event.payload.path ?? event.payload.ref,
          branch: event.payload.branch,
        }
      } else if (event.type === 'workspace.released') {
        acc.open = null
      }
    }
  },
  finish: (acc) => (acc.open === null ? null : { ...acc.open }),
})

export function selectOpenWorkspace(events: readonly AbEvent[]): OpenWorkspaceLocation | null {
  return openWorkspaceReducer.reduce(events)
}

export function diagnosticArtifact(diagnostic: BuildRunnerDiagnostic): ArtifactInput {
  return {
    kind: BUILD_RUNNER_DIAGNOSTIC_ARTIFACT,
    content: JSON.stringify(diagnostic),
    metadata: { instance: diagnostic.instance, outcome: diagnostic.outcome },
  }
}

export function parseDiagnostic(artifact: Artifact): BuildRunnerDiagnostic | null {
  try {
    const value = JSON.parse(
      new TextDecoder().decode(artifact.content),
    ) as Partial<BuildRunnerDiagnostic>
    if (
      typeof value.instance !== 'string' ||
      typeof value.error !== 'string' ||
      !['lease-held', 'setup-failed', 'failed'].includes(value.outcome ?? '')
    ) {
      return null
    }
    return value as BuildRunnerDiagnostic
  } catch {
    return null
  }
}
