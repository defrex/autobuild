import { ticketGrantRequest } from '../ports/tickets/grants'
/**
 * Crash-safe repository-scoped harvest workflow: scan -> synthesize <-> review
 * -> file. It reuses `converge` for adversarial review semantics while every
 * durable boundary lives in the repository journal, so a replacement process
 * resumes the claimed snapshot rather than starting a duplicate run.
 */
import { withStoreCaller } from '../store/caller-attribution'
import { join } from 'node:path'
import { loadConfig } from '../config/load'
import type { HarvestExecutionEnvironment } from '../ports/workspace/harvest-execution'
import type { HarvestRunnerLaunch } from '../ports/workspace/harvest-execution'
import { loadPlugins } from '../plugins/load'
import { materializePluginRuntimes } from '../plugins/runtimes'
import { randomIds, randomUuids } from '../ids'
import { createTicketSource } from '../ports/tickets/create'
import { createProductionRuntimes } from '../ports/runner/production'
import type { BuildStore } from '../store/types'
import { systemClock } from '../store/types'
import { openProductionStore, type StoreOpener } from '../cli/store-opening'
import { resolveRepoStatePaths } from '../cli/repo-state'
import { DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS } from '../kernel/harvest'
import { HarvestRunner } from './harvest-runner'
import { GITHUB_REQUIRE_CREDENTIAL_ENV } from '../ports/forge/github-transport'

export type { HarvestExecutionEnvironment }

/** Guest-side ticket-source arguments, identical to what a local harvest in
 * this checkout would pass: targetRepo is the physical guest checkout, and
 * localStateRoot follows the same store-selection precedence rule the host's
 * `resolveRepoStatePaths` applies (remote store → checkout-local `.autobuild`,
 * local store → the resolved store ref). A relative or defaulted
 * `[tickets].dir` therefore resolves identically on host and guest. */
export function guestTicketSourceArgs(
  input: HarvestRunnerLaunch,
  workspacePath: string,
): { targetRepo: string; localStateRoot: string } {
  const paths = resolveRepoStatePaths({
    repo: input.repo,
    checkout: workspacePath,
    storeRef: input.storeRef,
  })
  return { targetRepo: paths.checkout, localStateRoot: paths.localStateRoot }
}

/** Guest-side composition. The launch envelope supplies identity, lease
 * adoption, and environment provenance only; configuration comes from the
 * guest checkout and the hosted Store/ticket authority from the forwarded
 * environment — the same kernel class a local harvest runs, so filed
 * proposals, creation keys, and idempotency are byte-identical. Ticket-source
 * composition likewise matches a local harvest in this checkout: a relative
 * or defaulted `[tickets].dir` resolves against the guest checkout and the
 * selected local state root (see `guestTicketSourceArgs`). */
export function runHarvestChild(
  input: HarvestRunnerLaunch,
  env: Record<string, string | undefined> = process.env,
  openStore: StoreOpener = openProductionStore,
  /** Guest checkout root. The provider launches the runner with this as cwd. */
  workspacePath: string = process.cwd(),
): Promise<void> {
  // Every hosted request this runner makes, its ticket-grant renewals
  // included, is attributed to its harvest execution.
  return withStoreCaller(
    {
      kind: 'runner',
      runner: 'harvest',
      execution: input.instance,
      ...(input.preparedRun ? { harvest: input.preparedRun.run } : {}),
    },
    () => runHarvestChildInScope(input, env, openStore, workspacePath),
  )
}

async function runHarvestChildInScope(
  input: HarvestRunnerLaunch,
  env: Record<string, string | undefined>,
  openStore: StoreOpener,
  workspacePath: string,
): Promise<void> {
  const fullStore: BuildStore = openStore(input.storeRef, env.AB_TOKEN)
  const ticketAuthority =
    env.AB_TICKET_URL && env.AB_TICKET_TOKEN
      ? { url: env.AB_TICKET_URL, token: env.AB_TICKET_TOKEN }
      : undefined
  const renewTickets = ticketAuthority
    ? setInterval(() => {
        void ticketGrantRequest(ticketAuthority.url, ticketAuthority.token, {
          action: 'renew',
          repo: input.repo,
        }).catch(() => {
          // Expiry denies subsequent ticket operations; never regain project authority.
        })
      }, 60_000)
    : undefined
  try {
    const config = await loadConfig(join(workspacePath, 'autobuild.toml'))
    // Full build-child composition parity, in the same order: plugins load
    // first or materializePluginRuntimes silently no-ops and leaves any
    // plugin-provided runtime unrouted in the guest.
    // Guest tolerance (AUT-517): a harvest runner launch is always
    // environment-supervised — the process is structurally a guest and never
    // constructs a workspace provider — so a configured provider plugin the
    // guest cannot resolve is skipped with a notice instead of failing.
    const plugins = await loadPlugins(config.plugins, workspacePath, {
      packageRoot: input.repo,
      ...(input.supervision.kind === 'environment' ? { guest: true } : {}),
    })
    const { runtimes: builtins } = createProductionRuntimes()
    const runtimes = await materializePluginRuntimes(builtins, plugins, {
      repoRoot: workspacePath,
      env,
    })
    // Ticket-source composition matches a local harvest in this checkout: a
    // relative or defaulted [tickets].dir resolves against the guest checkout
    // and the selected local state root, never the host-side repo identity.
    const { targetRepo, localStateRoot } = guestTicketSourceArgs(input, workspacePath)
    const tickets = await createTicketSource(
      config.tickets,
      { ...env, AB_HARVEST: input.preparedRun?.run ?? input.instance },
      targetRepo,
      localStateRoot,
      plugins,
    )

    const runner = new HarvestRunner({
      store: fullStore,
      tickets,
      config,
      runtimes,
      repo: input.repo,
      workspacePath,
      ids: randomIds(),
      uuids: randomUuids(),
      clock: systemClock,
      instance: input.instance,
      ...(input.preparedRun ? { preparedRun: input.preparedRun } : {}),
      // The launching invocation's holder, matched against this execution's
      // authorization. A prepared guest's authority is that durable fact: it
      // never claims, renews or releases the repository lease, so `--once`
      // teardown and a successor's claim do not fence it.
      ...(input.leaseHolder !== undefined ? { leaseHolder: input.leaseHolder } : {}),
      ...(input.environment !== undefined ? { environment: input.environment } : {}),
      sessionEnv: {
        ...(env.AB_TICKET_URL ? { AB_TICKET_URL: env.AB_TICKET_URL } : {}),
        ...(env.AB_TICKET_TOKEN ? { AB_TICKET_TOKEN: env.AB_TICKET_TOKEN } : {}),
        AB_STORE: input.storeRef,
        ...(env.AB_TOKEN !== undefined && env.AB_TOKEN !== '' ? { AB_TOKEN: env.AB_TOKEN } : {}),
        ...(env[GITHUB_REQUIRE_CREDENTIAL_ENV] === '1'
          ? { [GITHUB_REQUIRE_CREDENTIAL_ENV]: '1' }
          : {}),
      },
      opts: {
        maxRecoveryAttempts: DEFAULT_MAX_HARVEST_RECOVERY_ATTEMPTS,
      },
    })
    await runner.run()
  } finally {
    if (renewTickets) clearInterval(renewTickets)
    try {
      if (ticketAuthority)
        await ticketGrantRequest(ticketAuthority.url, ticketAuthority.token, {
          action: 'revoke',
          repo: input.repo,
        })
    } finally {
      try {
        await fullStore.close()
      } catch {
        // Process teardown cannot change the already-durable runner outcome.
      }
    }
  }
}
