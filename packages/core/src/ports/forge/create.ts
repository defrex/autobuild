import { resolve } from 'node:path'
import type { PluginFactoryContext } from '../../plugins/manifest'
import type { AdapterRegistration, PluginRegistry } from '../../plugins/registry'
import type { Forge } from '../types'
import type { Exec } from '../workspace/git-worktree'
import { GitHubForge } from './github'
import { LocalGitForge } from './local-git'

const EMPTY_CONFIG: Readonly<Record<string, unknown>> = Object.freeze({})

function reason(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/** Resolve a forge selector without constructing the adapter. Composition
 * boundaries use this before opening stores or invoking injectable wiring. */
export function resolveForgeRegistration(
  name: string,
  registry: PluginRegistry,
): AdapterRegistration<(context: PluginFactoryContext) => Forge | Promise<Forge>> {
  const registration = registry.forges.get(name)
  if (registration !== undefined) return registration

  const available = [...registry.forges.keys()].sort()
  throw new Error(
    `unknown forge adapter ${JSON.stringify(name)}; available forges: ${available.join(', ')}`,
  )
}

/** Construct the configured Forge lazily from the validated startup catalog.
 * The selected object is returned by identity so optional capabilities such as
 * `prAttachments` remain authoritative. */
export async function createForge(opts: {
  name: string
  registry: PluginRegistry
  env: Readonly<Record<string, string | undefined>>
  repoRoot: string
  /** Explicit repository identity (normalized origin). Origin-mode dispatch
   * passes it so the builtin GitHub forge never probes a local checkout. */
  repository?: string
  /** Subprocess seam for the builtin GitHub forge's Git commands, including
   * `kernelExec`. Absent, the adapter spawns from the host `PATH`. */
  exec?: Exec
  /** Process label for the builtin GitHub forge: refuse requests that would
   * go out without a credential. Plugins and `local-git` ignore it. */
  requireCredential?: string
  /** Host fetch for the builtin GitHub forge and the plugin factory
   * context; absent ⇒ global `fetch`. */
  fetchFn?: typeof fetch
  /** Plugin factory context `invocationSignal`; absent ⇒ `() => undefined`. */
  invocationSignal?: () => AbortSignal | undefined
}): Promise<Forge> {
  const registration = resolveForgeRegistration(opts.name, opts.registry)
  if (registration.owner.kind === 'builtin') {
    if (opts.name === 'github') {
      return new GitHubForge({
        env: opts.env,
        repoRoot: opts.repoRoot,
        ...(opts.repository !== undefined ? { repository: opts.repository } : {}),
        ...(opts.exec !== undefined ? { exec: opts.exec } : {}),
        ...(opts.requireCredential !== undefined
          ? { requireCredential: opts.requireCredential }
          : {}),
        ...(opts.fetchFn !== undefined ? { fetchFn: opts.fetchFn } : {}),
      })
    }
    if (opts.name === 'local-git') return new LocalGitForge({ repoRoot: opts.repoRoot })
    throw new Error(`builtin forge adapter ${JSON.stringify(opts.name)} has no constructor`)
  }

  if (registration.factory === undefined) {
    throw new Error(
      `forge adapter ${JSON.stringify(opts.name)} from plugin ` +
        `${JSON.stringify(registration.owner.name)} has no factory`,
    )
  }

  try {
    return await registration.factory({
      config: EMPTY_CONFIG,
      env: opts.env,
      repoRoot: resolve(opts.repoRoot),
      fetch: opts.fetchFn ?? globalThis.fetch,
      invocationSignal: opts.invocationSignal ?? (() => undefined),
    })
  } catch (error) {
    throw new Error(
      `forge adapter ${JSON.stringify(opts.name)} from plugin ` +
        `${JSON.stringify(registration.owner.name)} failed to initialize: ${reason(error)}`,
      { cause: error },
    )
  }
}
