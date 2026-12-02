import { ownsDispatchPresentation } from './dispatch-presentation-ownership'
import { guardForge } from '../kernel/guarded-forge'
import { scopeLocalStoreToPhaseSession } from '../store/phase-session'
import { openProductionStore } from './store-opening'
/**
 * Shared wiring for the `ab` process entry points. Production calls this with
 * argv only; the repo-local hot entry may additionally supply a per-paint
 * dashboard renderer resolver. All command routing and resource cleanup stay
 * identical between the two entries.
 */
import { join } from 'node:path'
import { isSessionlessInvocation, runCli } from './main'
import { cliStoreCaller, withStoreCaller } from '../store/caller-attribution'
import { createUpgradeAgentResolver } from './upgrade-agent'
import { loadDotEnv } from './dotenv'
import {
  MissingAmbientContextError,
  resolveCliEnv,
  resolveHarvestCliEnv,
  resolveJudgeCliEnv,
} from './env'
import { isRemoteStoreRef } from './repo-state'
import {
  scopeLocalStoreToJudgeSession,
  scopeRemoteStoreToJudgeSession,
} from '../store/phase-session'
import { openProductionSessionStore } from './store-opening'
import { judgeAccountRedaction } from './judge'
import { processTerminal, processTerminalInput } from './terminal'
import type { TerminalRestoreProcess } from './terminal-restore'
import type { DashboardRendererResolver } from './dashboard/render'
import { loadConfig } from '../config/load'
import { loadPlugins } from '../plugins/load'
import { createForge } from '../ports/forge/create'
import { spawnExec } from '../ports/workspace/git-worktree'
import { randomIds } from '../ids'
import { systemClock } from '../store/types'
import { resolveMainRepo } from './repo-state'

import {
  installWatchTermination,
  usesGenericSessionlessSigintHandler,
  installSessionlessSigintHandler,
  withDispatchTerminalRestore,
} from './binary-lifecycle'

/** Every hosted request this invocation makes is attributed to the command
 * that made it (a runner session, an operator command, or a dispatcher). */
export function runDirectBinary(
  argv: string[],
  resolveDashboardRenderer?: DashboardRendererResolver,
  options: { supervised?: boolean } = {},
): Promise<number> {
  return withStoreCaller(cliStoreCaller(argv, process.env), () =>
    runDirectBinaryInScope(argv, resolveDashboardRenderer, options),
  )
}

async function runDirectBinaryInScope(
  argv: string[],
  resolveDashboardRenderer: DashboardRendererResolver | undefined,
  options: { supervised?: boolean },
): Promise<number> {
  const command = argv[0]
  // Version identity is installation-local and offline; do not inspect even a
  // repository-local .env before routing it.
  if (command !== '--version') {
    // Local .env supplies developer-set secrets (e.g. LINEAR_API_KEY); real
    // environment variables always win over .env values.
    loadDotEnv(join(process.cwd(), '.env'), process.env)
  }

  delete process.env.AB_DISPATCH_GENERATION

  let watchTermination: ReturnType<typeof installWatchTermination> | undefined
  const unscopedDeps = {
    workspacePath: process.cwd(),
    processEnv: process.env,
    exec: spawnExec,
    stdout: (line: string) => {
      if (watchTermination) {
        watchTermination.write(line)
        return
      }
      if (command !== 'dispatch' || ownsDispatchPresentation()) console.log(line)
    },
    flushStdout: async () => {
      await watchTermination?.flush()
    },
    stderr: (line: string) => {
      if (command !== 'dispatch' || ownsDispatchPresentation()) console.error(line)
    },
  }

  // Sessionless commands resolve their own repository/store and do not require
  // a phase tuple; durable controls also take a target slug and inspect raw
  // AB_SESSION/AB_BUILD only to reject self-control. The flat-name set and
  // mixed nested-command classifier live beside the switch in main.ts.
  if (isSessionlessInvocation(argv)) {
    // The dispatch watch loop runs until SIGINT; abort the signal so it exits
    // cleanly at the next tick boundary (§15.6-C: in-flight leases expire and
    // a future dispatch re-attaches).
    const controller = new AbortController()
    // `ab web` (not `ab web status`) catches SIGTERM/SIGHUP too, so its
    // runtime record is removed before the signal is re-raised.
    if (command === 'watch' || (command === 'web' && argv[1] !== 'status'))
      watchTermination = installWatchTermination(controller)
    const onSigint = (): void => controller.abort('SIGINT')
    const ownsSigint = usesGenericSessionlessSigintHandler(command)
    const terminal = processTerminal(process.stdout)
    const removeSigint = installSessionlessSigintHandler(command, onSigint)
    try {
      const code = await withDispatchTerminalRestore(
        command,
        terminal,
        () =>
          runCli(argv, {
            ...unscopedDeps,
            ...(ownsSigint ? { signal: controller.signal } : {}),
            // `ab dispatch`'s dashboard seam: interactive iff stdout is a real
            // TTY, so a pipe or redirect silently gets plain output.
            terminal,
            input: processTerminalInput(process.stdin),
            ...(command === 'init'
              ? { initInteractive: process.stdin.isTTY === true && process.stdout.isTTY === true }
              : {}),
            upgradeResolverFactory: createUpgradeAgentResolver,
            ...(resolveDashboardRenderer !== undefined ? { resolveDashboardRenderer } : {}),
          }),
        process as unknown as TerminalRestoreProcess,
        (signal) => controller.abort(signal),
        options,
      )
      return watchTermination ? await watchTermination.complete(code) : code
    } finally {
      watchTermination?.close()
      removeSigint()
    }
  }

  if (command === 'harvest') {
    let harvestEnv: ReturnType<typeof resolveHarvestCliEnv>
    try {
      harvestEnv = resolveHarvestCliEnv(process.env)
    } catch (error) {
      if (error instanceof MissingAmbientContextError) {
        return runCli(argv, unscopedDeps)
      }
      console.error(error instanceof Error ? error.message : String(error))
      return 1
    }
    const store = openProductionSessionStore(harvestEnv)
    try {
      return await runCli(argv, {
        ...unscopedDeps,
        store,
        harvestEnv,
        ids: randomIds(),
        clock: systemClock,
      })
    } finally {
      await store.close()
    }
  }

  if (command === 'judge') {
    let judgeEnv: ReturnType<typeof resolveJudgeCliEnv>
    try {
      judgeEnv = resolveJudgeCliEnv(process.env)
    } catch (error) {
      if (error instanceof MissingAmbientContextError) {
        return runCli(argv, unscopedDeps)
      }
      console.error(error instanceof Error ? error.message : String(error))
      return 1
    }
    const judgeRedact = judgeAccountRedaction(process.env)
    // A local judge holds no store: its preference goes to its outbox.
    if (judgeEnv.store === undefined)
      return runCli(argv, {
        ...unscopedDeps,
        judgeEnv,
        ...(judgeRedact !== undefined ? { judgeRedact } : {}),
      })
    // A judge's store handle appends its one preference and refuses every
    // read; a remote server is the authority behind the same refusals. A
    // local store path is never set by the runner; set by hand, it is guarded
    // the same way.
    const inner = openProductionStore(judgeEnv.store, judgeEnv.token)
    const scope = {
      build: judgeEnv.build,
      panel: judgeEnv.panel,
      judge: judgeEnv.judge,
      session: judgeEnv.session,
    }
    const store = isRemoteStoreRef(judgeEnv.store)
      ? scopeRemoteStoreToJudgeSession(inner, scope)
      : scopeLocalStoreToJudgeSession(inner, scope)
    try {
      return await runCli(argv, { ...unscopedDeps, store, judgeEnv })
    } finally {
      await store.close()
    }
  }

  let cliEnv: ReturnType<typeof resolveCliEnv>
  try {
    cliEnv = resolveCliEnv(process.env)
  } catch (error) {
    if (error instanceof MissingAmbientContextError) {
      return runCli(argv, unscopedDeps)
    }
    console.error(error instanceof Error ? error.message : String(error))
    return 1
  }

  // A scoped phase process is composed from the build worktree's immutable
  // configuration just like dispatch. Load and select the forge before opening
  // the store so plugin failures cannot partially execute terminal plumbing.
  // Guest tolerance (AUT-517), always on here: in checkout mode `ab dispatch`
  // already failed startup if a configured plugin did not resolve, and
  // origin-mode phase processes only run inside guests — so an unresolvable
  // bare specifier here can only be the provider-plugin case, which a phase
  // process (never constructing workspace providers) may skip.
  let forge: Awaited<ReturnType<typeof createForge>>
  try {
    const repoRoot = process.cwd()
    const packageRoot = await resolveMainRepo(repoRoot, spawnExec)
    const config = await loadConfig(join(repoRoot, 'autobuild.toml'))
    const plugins = await loadPlugins(config.plugins, repoRoot, {
      packageRoot,
      guest: true,
    })
    forge = await createForge({
      name: config.forge,
      registry: plugins,
      env: process.env,
      repoRoot,
    })
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error))
    return 1
  }

  const kernelStore = openProductionStore(cliEnv.store, cliEnv.token)
  const store = scopeLocalStoreToPhaseSession(kernelStore, {
    kind: 'build',
    id: cliEnv.build,
    session: cliEnv.session,
  })
  try {
    const record = await store.getBuild(cliEnv.build)
    if (record)
      forge = guardForge(forge, {
        store: kernelStore,
        repo: record.repo,
        name: forge.name,
        wait: true,
        scope: { process: `phase session ${cliEnv.session} (build ${cliEnv.build})` },
      })
    return await runCli(argv, {
      ...unscopedDeps,
      store,
      env: cliEnv,
      forge,
      ids: randomIds(),
      clock: systemClock,
    })
  } finally {
    await store.close()
  }
}
