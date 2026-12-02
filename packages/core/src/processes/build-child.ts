import { composeBuildConfig } from '../config/live'
import { withStoreCaller } from '../store/caller-attribution'
import { readVerifyPipeline } from '../config/pipeline-source'
import { guardForge } from '../kernel/guarded-forge'
import { isRemoteWorkspace } from '../events/workspace-remote'
import { readBuildFacts } from '../store/reduced-reads'
import { hostname } from 'node:os'
import { createForge } from '../ports/forge/create'
import { GITHUB_REQUIRE_CREDENTIAL_ENV } from '../ports/forge/github-transport'
import { withWorkspaceAncestry } from '../ports/forge/workspace-ancestry'
import { createProductionRuntimes } from '../ports/runner/production'
import { spawnExec } from '../ports/workspace/git-worktree'
import { loadPlugins } from '../plugins/load'
import { materializePluginRuntimes } from '../plugins/runtimes'
import { randomIds } from '../ids'
import { systemClock, type BuildStore } from '../store/types'
import { openProductionStore } from '../cli/store-opening'
import { BuildRunner, LeaseHeldError, SetupFailureError } from './build-runner'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  diagnosticArtifact,
  parseEffectiveBuildConfig,
  type BuildRunnerDiagnosticOutcome,
} from './build-execution-state'
import type { BuildExecutionStart } from '../ports/workspace/build-execution'

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/** Child-side composition. The launch envelope supplies identity only; all
 * execution location/configuration is discovered through the scoped Store.
 * `opts.guest` marks a structurally guest process (environment-supervised
 * launch): plugin loading then tolerates a configured package specifier the
 * guest cannot resolve — guests never construct workspace providers, so a
 * provider plugin configured in autobuild.toml is skipped with a notice
 * instead of failing the build (AUT-517). */
export function runBuildChild(
  input: BuildExecutionStart,
  env: Record<string, string | undefined> = process.env,
  openStore: (ref: string, token?: string) => BuildStore = openProductionStore,
  opts: { guest?: boolean; shutdownSignal?: AbortSignal } = {},
): Promise<void> {
  // Every hosted request this runner makes is attributed to its build.
  return withStoreCaller(
    { kind: 'runner', runner: 'build', build: input.slug, execution: input.instance },
    () => runBuildChildInScope(input, env, openStore, opts),
  )
}

async function runBuildChildInScope(
  input: BuildExecutionStart,
  env: Record<string, string | undefined>,
  openStore: (ref: string, token?: string) => BuildStore,
  opts: { guest?: boolean; shutdownSignal?: AbortSignal },
): Promise<void> {
  const fullStore = openStore(input.storeRef, env.AB_TOKEN)
  const store = fullStore.scopeBuild(input.slug)
  try {
    const record = await store.getBuild(input.slug)
    if (record === null) throw new Error(`unknown build ${JSON.stringify(input.slug)}`)
    const workspace = (await readBuildFacts(store, input.slug)).value.workspace
    if (workspace === null) {
      throw new Error(`build ${JSON.stringify(input.slug)} has no open durable workspace`)
    }
    if (workspace.ref !== input.workspaceRef) {
      throw new Error(
        `build ${JSON.stringify(input.slug)} workspace changed from launch ref ` +
          `${JSON.stringify(input.workspaceRef)} to ${JSON.stringify(workspace.ref)}`,
      )
    }
    const configArtifact = await store.getArtifact(input.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
    if (configArtifact === null) {
      throw new Error(`build ${JSON.stringify(input.slug)} has no effective config artifact`)
    }
    let currentConfig = parseEffectiveBuildConfig(configArtifact)
    const plugins = await loadPlugins(currentConfig.plugins, workspace.path ?? workspace.ref, {
      packageRoot: record.repo,
      ...(opts.guest === true ? { guest: true } : {}),
    })
    const { runtimes: builtins } = createProductionRuntimes()
    const runtimes = await materializePluginRuntimes(builtins, plugins, {
      repoRoot: workspace.path ?? workspace.ref,
      env,
    })
    const workspaceRemote = opts.guest === true || isRemoteWorkspace(workspace)
    const created = await createForge({
      name: currentConfig.forge,
      registry: plugins,
      env,
      repoRoot: workspace.path ?? workspace.ref,
    })
    // A remote guest holds no forge credential: ancestry proofs run through the
    // workspace's own Git read channel instead of an anonymous API request.
    // The runner's limits are its own; only the dispatcher pauses the repository.
    const forge = guardForge(
      workspaceRemote
        ? withWorkspaceAncestry(created, {
            exec: spawnExec,
            workspacePath: workspace.path ?? workspace.ref,
          })
        : created,
      {
        store: fullStore,
        repo: record.repo,
        name: currentConfig.forge,
        wait: true,
        scope: { process: `build-runner ${input.slug}` },
      },
    )
    const getConfig = async () => {
      const latest = await store.getArtifact(input.slug, BUILD_EFFECTIVE_CONFIG_ARTIFACT)
      if (latest === null) return currentConfig
      try {
        const parsed = parseEffectiveBuildConfig(latest)
        // Deployment reloads may race a runner capture. The runner resolves
        // build-owned sections through the capture's immutable revision.
        currentConfig = composeBuildConfig(currentConfig, parsed)
      } catch {
        // The dispatcher publishes only validated snapshots. If storage is
        // externally corrupted, preserve the child's last valid boundary.
      }
      return currentConfig
    }

    const runner = new BuildRunner({
      store,
      config: currentConfig,
      getConfig,
      readVerifyPipeline: () => readVerifyPipeline(workspace.path ?? workspace.ref, spawnExec),
      runtimes,
      workspacePath: workspace.path ?? workspace.ref,
      workspaceProvider: workspace.provider,
      workspaceRemote,
      shutdownSignal: opts.shutdownSignal,
      branch: workspace.branch,
      slug: input.slug,
      exec: spawnExec,
      forge,
      ids: randomIds(),
      clock: systemClock,
      instance: input.instance,
      host: hostname(),
      sessionEnv: {
        AB_STORE: input.storeRef,
        ...(env.AB_TOKEN !== undefined && env.AB_TOKEN !== '' ? { AB_TOKEN: env.AB_TOKEN } : {}),
        ...(env[GITHUB_REQUIRE_CREDENTIAL_ENV] === '1'
          ? { [GITHUB_REQUIRE_CREDENTIAL_ENV]: '1' }
          : {}),
      },
    })
    await runner.run()
  } catch (error) {
    let outcome: BuildRunnerDiagnosticOutcome = 'failed'
    if (error instanceof LeaseHeldError) outcome = 'lease-held'
    else if (error instanceof SetupFailureError) outcome = 'setup-failed'
    try {
      await store.putArtifact(
        input.slug,
        diagnosticArtifact({ instance: input.instance, outcome, error: message(error) }),
      )
    } catch {
      // Store reachability failures cannot be diagnosed through that Store.
    }
    throw error
  } finally {
    try {
      await fullStore.close()
    } catch {
      // Process teardown cannot change the already-durable runner outcome. A
      // close failure after a clean park must not turn truthful Store state
      // into a synthetic failed child settlement.
    }
  }
}
