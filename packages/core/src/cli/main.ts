/**
 * `ab` — the only channel between agents and the store, and the enforcement
 * point of the entire ontology (SPEC §8). This module is pure routing: every
 * dependency is injected via CliDeps, so the whole surface is testable over
 * fakes; wiring real deps (resolved env, resolved store, real forge, real
 * exec, random ids) is `src/cli/binary.ts`'s job.
 *
 * Errors go to stderr with exit code 1, formatted as agent feedback (D6):
 * what was wrong and what would be accepted, so the in-session correction
 * loop is immediate and cheap.
 */
import { readFile } from 'node:fs/promises'
import { join } from 'node:path'
import type { TicketRef } from '../ontology'
import type { Clock } from '../store/types'
import type { BuildStore } from '../store/types'
import { textContent } from '../store/types'
import type { Forge } from '../ports/types'
import { spawnExec, type Exec } from '../ports/workspace/git-worktree'
import type { IdSource } from '../ids'
import { multiFlag, parseArgs, stringFlag, type ParsedArgs } from './args'
import type { BuildControlAction, BuildControlResult, SpecBodySource } from './build-control'
import type { BulkDirection } from './bulk-control'
import type { ContextManifest } from './context'
import { parseDispatchArgs } from './dispatch-args'
import type { DashboardRendererResolver } from './dashboard/render'
import type { TerminalInput, TerminalOut } from './terminal'
import type { CliEnv, HarvestCliEnv, JudgeCliEnv } from './env'
import type { validateInitReadiness } from './init-validation'
import { loadDotEnv } from './dotenv'
import type { RuntimeRegistry } from '../ports/runner/runtime'
import type { SetupAgentLauncher } from './init-agent'
import { recognizeHelpRequest, renderCommandHelp, renderTopLevelHelp } from './help'
import type { PluginContractSubprocess } from './plugin'
import type { StoreOpener } from './store-opening'
import type { CompatibilityFetch } from './upgrade-compatibility'
import type { ResolveConflict } from './upgrade'
import type { UpgradeCommitContext } from './upgrade-commit'
import { formatInstalledVersion, readDistributionIdentity } from './installation'
import type { SelfUpdateCommand, SelfUpdateOptions, SelfUpdateResult } from './self-update'
import type { HarvestCliDeps } from './harvest'
import type { ObjectiveChanges } from '../objective'
import type { PinnedAsset } from '../events/payloads'

/**
 * Commands that run OUTSIDE phase sessions (§16.3, §8.8, §3.3). Repository
 * commands resolve the cwd; durable controls additionally take a target build
 * slug. None requires the ambient AB_* phase tuple.
 *
 * `src/cli/binary.ts` routes through `isSessionlessInvocation` below. This set
 * owns flat command names; that helper additionally owns the few mixed nested
 * namespaces (`artifact download`, `harvest status`). The `builds`, `build
 * status`, and `artifact download` shells remain on this operator-sessionless
 * route but use their dedicated Store opener to honor a complete ambient phase
 * identity and reject malformed identity. Everything else first attempts
 * strict ambient resolution in `binary.ts`. Keeping classification beside the
 * switch makes it unit-testable.
 */
export const SESSIONLESS_COMMANDS = new Set([
  'operator',
  'init',
  'connect',
  'disconnect',
  'forge',
  'secrets',
  'accounts',
  'upgrade',
  'update',
  'ticket',
  'dispatch',
  'builds',
  'landings',
  'merges',
  'merge',
  'build',
  'watch',
  'wait',
  'web',
  'mcp',
  'repository',
  'restack',
  'objective',
  'pause',
  'resume',
  'hold',
  'land',
  'priority',
  'auto-merge',
  'answer',
  'reopen',
  'abort',
  'start',
  'models',
  'plugin',
  'help',
  '--help',
  '-h',
  '--version',
])

/** Nested namespaces can mix operator and phase forms. `artifact download`
 * uses operator-sessionless routing plus ambient-aware read authority; put/get
 * remain phase-only. */
export function isSessionlessInvocation(argv: readonly string[]): boolean {
  const command = argv[0]
  return (
    command === undefined ||
    recognizeHelpRequest(argv) !== undefined ||
    SESSIONLESS_COMMANDS.has(command) ||
    (command === 'artifact' && argv[1] === 'download') ||
    (command === 'harvest' && argv[1] === 'status')
  )
}

export interface CliDeps {
  store: BuildStore
  /** Resolved ambient auth (D8) — see resolveCliEnv (src/cli/env.ts). */
  env: CliEnv
  workspacePath: string
  forge: Forge
  exec: Exec
  ids: IdSource
  clock: Clock
  stdout: (line: string) => void
  stderr: (line: string) => void
}

/**
 * What `runCli` minimally needs. `ab init` and `ab upgrade` run OUTSIDE
 * build sessions (§16.3) — they take a repo path, not a build, and must
 * work with no AB_* environment — so the session surface is optional here.
 * The binary also uses this narrow shape when ambient phase context is absent,
 * allowing requireSession/requireHarvestSession to return namespace-aware
 * guidance without constructing a store. Full CliDeps satisfies this
 * structurally, so wired-up callers are unchanged.
 */
export interface SessionlessCliDeps {
  /** For init/upgrade this is just the cwd — the default target repo. */
  workspacePath: string
  stdout: (line: string) => void
  /** Drain watch output while termination cleanup still owns the store. */
  flushStdout?: () => Promise<void>
  stderr: (line: string) => void
  /** Raw process environment for sessionless store selection, operator
   * provenance/self-control checks, and adapter secrets; distinct from `env`,
   * the resolved phase-session tuple. */
  processEnv?: Record<string, string | undefined>
  /** Stop signal for long-running sessionless commands (`ab dispatch`'s watch
   * loop); the binary aborts it on SIGINT. */
  signal?: AbortSignal
  /** Interactive output seam for live dispatch and upgrade rendering. Absent ⇒
   * non-interactive ⇒ plain, line-oriented output. */
  terminal?: TerminalOut
  /** Raw keyboard seam for interactive dispatch and upgrade controls. */
  input?: TerminalInput
  /** True only when both stdin and stdout are interactive terminals. */
  initInteractive?: boolean
  /** Injectable direct interactive child-process seam for init tests. */
  initLauncher?: SetupAgentLauncher
  /** Injectable init detection registry; production uses shipped registrations. */
  initRuntimes?: RuntimeRegistry
  /** Complete readiness seam for CLI routing tests. */
  initValidation?: typeof validateInitReadiness
  /** Optional per-paint presentation lookup used only by the repo-local dev
   * entry. The published binary never supplies it. */
  resolveDashboardRenderer?: DashboardRendererResolver
  /** Distribution root overrides are test-only; production resolves relative
   * to the running module, independent of the current repository. */
  distributionRoot?: string
  /** Self-update seams keep release/package-manager orchestration testable. */
  compatibilityFetch?: CompatibilityFetch
  selfUpdateCommand?: SelfUpdateCommand
  selfUpdate?: (options: SelfUpdateOptions) => Promise<SelfUpdateResult>
  /** Production supplies the tool-free upgrade agent; tests inject a fake.
   * Construction is deferred until a skill actually conflicts. */
  upgradeResolverFactory?: (opts: {
    targetRepo: string
    env: Record<string, string | undefined>
  }) => ResolveConflict
  /** Injectable child-process seam for plugin contract CLI tests. */
  pluginSubprocess?: PluginContractSubprocess
  /** Injectable store-adapter seam for operator-sessionless commands, including
   * ambient-authority-aware reads; production composes the real adapter. */
  openStore?: StoreOpener
  store?: BuildStore
  env?: CliEnv
  harvestEnv?: HarvestCliEnv
  judgeEnv?: JudgeCliEnv
  /** Redacts account secrets from a judge's outbox preference. */
  judgeRedact?: (text: string) => string
  forge?: Forge
  exec?: Exec
  ids?: IdSource
  clock?: Clock
}

/** Narrow to full session deps, or fail with agent feedback (D6). */
function requireHarvestSession(command: string, deps: SessionlessCliDeps): HarvestCliDeps {
  const { store, harvestEnv: env, ids } = deps
  if (store === undefined || env === undefined || ids === undefined) {
    throw new Error(
      `'ab harvest ${command}' runs inside a harvest agent session — the ` +
        'runner sets AB_STORE, AB_REPO, AB_HARVEST, AB_PHASE, and AB_SESSION.',
    )
  }
  return { store, env, ids, workspacePath: deps.workspacePath }
}

function requireSession(command: string, deps: SessionlessCliDeps): CliDeps {
  const { store, env, forge, exec, ids, clock } = deps
  if (
    store === undefined ||
    env === undefined ||
    forge === undefined ||
    exec === undefined ||
    ids === undefined ||
    clock === undefined
  ) {
    throw new Error(
      `'ab ${command}' runs inside a build session — the runner sets AB_STORE, ` +
        'AB_BUILD, AB_PHASE, AB_SESSION, AB_CONTEXT_DIR for every session (SPEC §8.1, D8). ' +
        'Use `ab help` for commands that run sessionless.',
    )
  }
  return { ...deps, store, env, forge, exec, ids, clock }
}

export function buildControlConfirmation(result: BuildControlResult): string {
  switch (result.kind) {
    case 'command': {
      const outcome: Record<typeof result.command, string> = {
        pause: 'pause requested',
        resume: 'resume requested',
        abort: 'abort requested',
        discard: 'discard requested',
        hold: 'merge hold requested',
        land: 'merge consent requested',
        priority: 'priority set',
        'auto-merge-on': 'auto-merge requested',
        'auto-merge-off': 'auto-merge cancelled',
      }
      if (result.event.type === 'build.abort-requested')
        return `build ${result.slug}: abort requested; ticket returns to ${result.event.payload.to ?? 'triage'}`
      if (result.event.type === 'build.hold-requested' && result.event.payload.reason !== undefined)
        return `build ${result.slug}: merge hold requested (reason: ${result.event.payload.reason})`
      if (result.event.type === 'build.priority-set')
        return `build ${result.slug}: priority set to ${result.event.payload.level ?? result.event.payload.priority}`
      return `build ${result.slug}: ${outcome[result.command]}`
    }
    case 'answered': {
      const plural = result.count === 1 ? '' : 's'
      if (result.acknowledged)
        return `build ${result.slug}: acknowledged ${result.count} escalation${plural} on the completed build; status stays done`
      const terminal = result.terminalSignal
      if (terminal !== undefined) {
        const ending =
          terminal.kind === 'terminal-status'
            ? `the build ${terminal.status === 'done' ? 'completed' : 'aborted'} while the answer was recorded${
                terminal.outcome !== undefined ? ` (${terminal.outcome})` : ''
              }; it will not restart`
            : terminal.kind === 'abort-requested'
              ? 'abort was requested during the action; the build will be aborted and will not restart'
              : `the PR ${terminal.state}; build completion is underway and it will not restart`
        return `build ${result.slug}: answered ${result.count} escalation${plural} with ${result.resolution}; ${ending}`
      }
      if (result.reviewRoundCeiling !== undefined) {
        const ceiling = result.reviewRoundCeiling
        return `build ${result.slug}: answered ${result.count} open escalation${plural} with ${result.resolution}; ${ceiling.loop} review round ceiling set to ${ceiling.value}${
          result.resumed ? '; resume requested' : ''
        }`
      }
      if (result.resolution === 'revise-spec') {
        const revision = result.specRev === undefined ? '' : ` (spec rev ${result.specRev})`
        if (result.nodeRevision)
          return `build ${result.slug}: revised node spec${revision}; collecting for a new verification cycle`
        if (result.authorizedEarlier === true) {
          return `build ${result.slug}: completed the spec revision recorded earlier${revision}; the body supplied now was not used${
            result.resumed ? '; resume requested' : ''
          }`
        }
        return `build ${result.slug}: answered ${result.count} escalation${plural} with revise-spec${revision}; restarting from plan${
          result.resumed ? '; resume requested' : ''
        }`
      }
      if (result.resolution === 'accept-target')
        return `build ${result.slug}: accepted the rewritten target for ${result.count} escalation${plural}; the build's own commits restack onto it${
          result.resumed ? '; resume requested' : ''
        }`
      if (result.resolution === 'dismiss-finding' && (result.remainingOpen ?? 0) > 0) {
        const remaining = result.remainingOpen ?? 0
        return `build ${result.slug}: dismissed ${result.count} escalation${plural}; ${remaining} blocker${
          remaining === 1 ? '' : 's'
        } remains (cites no review findings) — answer with guidance or an empty answer to retry`
      }
      return `build ${result.slug}: answered ${result.count} open escalation${plural} with ${result.resolution}${
        result.resumed ? '; resume requested' : ''
      }`
    }
    case 'reopened': {
      const revision = result.specRev === undefined ? '' : ` (spec rev ${result.specRev})`
      if (result.completedEarlier)
        return `build ${result.slug}: completed the reopen recorded earlier${revision}; the arguments supplied now were not used`
      return result.route === 'plan'
        ? `build ${result.slug}: reopened; consent revoked; ${result.specRev === undefined ? 'spec' : `spec rev ${result.specRev}`} recorded; restarting from plan — waiting for a slot`
        : `build ${result.slug}: reopened; consent revoked; returning to implement with feedback — waiting for a slot`
    }
    case 'answer-required':
      throw new Error('build-control requested interactive feedback for an explicit CLI command')
  }
}

/** A `--revise-spec <file>` body, read only when a revision is prepared. */
function suppliedSpecBody(specPath: string): SpecBodySource {
  return {
    kind: 'supplied',
    origin: `--revise-spec ${specPath}`,
    read: async (): Promise<string> => {
      try {
        return await readFile(specPath, 'utf8')
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
          throw new Error(
            `--revise-spec ${specPath}: file not found — expected a file holding the replacement spec body`,
          )
        }
        throw error
      }
    },
  }
}

/** The ticket body reader and asset preparation for a
 * `--revise-spec-from-ticket` revision. Assets are prepared from the source
 * the body was read through. */
function ticketSpecReaders(
  deps: SessionlessCliDeps,
  slug: string,
  storeRef: string | undefined,
  label: string,
): {
  readTicketBody: (ref: TicketRef, store: BuildStore, repo: string) => Promise<string>
  prepareTicketAssets: (ref: TicketRef, store: BuildStore, repo: string) => Promise<PinnedAsset[]>
} {
  let revisionTicketSource: import('../ports/types').TicketSource | undefined
  const readTicketBody = async (
    original: TicketRef,
    store: BuildStore,
    repo: string,
  ): Promise<string> => {
    const { openTicketSource } = await import('./ticket')
    const { currentTicketRef } = await import('../kernel/ticket-migrations')
    const { source } = await openTicketSource(
      {
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        ...(deps.exec !== undefined ? { exec: deps.exec } : {}),
        stdout: deps.stdout,
        ...(storeRef !== undefined ? { storeRef } : {}),
      },
      label,
    )
    revisionTicketSource = source
    const ref = await currentTicketRef(store, repo, source.name, original, slug)
    const ticket = await source.get(ref.id)
    if (ticket === null) {
      throw new Error(`ticket "${ref.id}" was not found in the configured ${source.name} source`)
    }
    if (
      ticket.ref.source !== ref.source ||
      (source.name !== 'hosted' && ticket.ref.id !== ref.id)
    ) {
      throw new Error(
        `ticket adapter returned ${ticket.ref.source}:${ticket.ref.id}, expected ${ref.source}:${ref.id}`,
      )
    }
    return ticket.body
  }
  return {
    readTicketBody,
    prepareTicketAssets: async (ref, store, repo) => {
      const { currentTicketRef } = await import('../kernel/ticket-migrations')
      const { preparePinnedAssets } = await import('../store/ticket-assets')
      if (!revisionTicketSource) throw new Error('ticket body must be read before preparing assets')
      return preparePinnedAssets(
        revisionTicketSource,
        store,
        repo,
        (await currentTicketRef(store, repo, revisionTicketSource.name, ref, slug)).id,
      )
    },
  }
}

async function runBuildControl(
  deps: SessionlessCliDeps,
  slug: string,
  action: BuildControlAction,
  storeRef?: string,
  readTicketBody?: (ref: TicketRef, store: BuildStore, repo: string) => Promise<string>,
  prepareTicketAssets?: (ref: TicketRef, store: BuildStore, repo: string) => Promise<PinnedAsset[]>,
): Promise<void> {
  if (deps.exec === undefined) {
    throw new Error(
      'build-control commands need an exec seam — this is a wiring bug in the ab binary',
    )
  }
  const { abBuildControl } = await import('./build-control')
  const { lazyTicketSource, openTicketSource } = await import('./ticket')
  const result = await abBuildControl({
    ...lazyTicketSource(() =>
      openTicketSource(
        {
          targetRepo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec!,
          stdout: deps.stdout,
          ...(storeRef !== undefined ? { storeRef } : {}),
        },
        `ab ${action.kind}`,
      ),
    ),
    targetRepo: deps.workspacePath,
    env: deps.processEnv ?? {},
    exec: deps.exec,
    slug,
    action,
    ...(storeRef !== undefined ? { storeRef } : {}),
    ...(readTicketBody !== undefined ? { readTicketBody } : {}),
    ...(prepareTicketAssets ? { prepareTicketAssets } : {}),
    ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
  })
  deps.stdout(buildControlConfirmation(result))
}

/**
 * The repository-wide form. Success renders the walk's summary; a partial walk
 * is the one failure this route owns rather than delegates — it reports what
 * did complete on stderr and exits 1, and nothing reaches stdout. Every other
 * error propagates to `runCli`'s stderr+1 handler.
 */
async function runBulkControl(
  deps: SessionlessCliDeps,
  direction: BulkDirection,
  opts: { json: boolean; storeRef?: string },
): Promise<number> {
  if (deps.exec === undefined) {
    throw new Error(
      'build-control commands need an exec seam — this is a wiring bug in the ab binary',
    )
  }
  const { abBulkControl, bulkControlLines, bulkFailureLines, BulkWalkError } = await import(
    './bulk-control'
  )
  try {
    const summary = await abBulkControl({
      targetRepo: deps.workspacePath,
      env: deps.processEnv ?? {},
      exec: deps.exec,
      direction,
      ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
      ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
    })
    if (opts.json) deps.stdout(JSON.stringify(summary, null, 2))
    else for (const line of bulkControlLines(summary)) deps.stdout(line)
    return 0
  } catch (error) {
    if (!(error instanceof BulkWalkError)) throw error
    if (opts.json) deps.stderr(JSON.stringify({ ...error.progress, error: error.message }, null, 2))
    else for (const line of bulkFailureLines(error)) deps.stderr(line)
    return 1
  }
}

function listFlag(parsed: ParsedArgs, name: string): string[] | undefined {
  const value = stringFlag(parsed, name)
  if (value === undefined) return undefined
  return value
    .split(',')
    .map((entry) => entry.trim())
    .filter((entry) => entry !== '')
}

function renderManifest(manifest: ContextManifest): string[] {
  const lines = [
    `context materialized for ${manifest.build} — ${manifest.phase}@${manifest.round}`,
    `required deposits: ${manifest.required.join(', ') || '(none)'}`,
    `allowed terminals: ${manifest.allowedTerminals.join(', ')}`,
    `directory: ${manifest.contextDir}`,
    `manifest: ${manifest.manifestPath}`,
  ]
  if (manifest.notesPath !== undefined) lines.push(`notes path: ${manifest.notesPath}`)
  if (manifest.commitRange !== undefined) {
    lines.push(`commit range: ${manifest.commitRange.base}..${manifest.commitRange.head}`)
  }
  if (manifest.conflict !== undefined) {
    lines.push(`conflict baseSha: ${manifest.conflict.baseSha}`)
  }
  if (manifest.step !== undefined) {
    lines.push(`verify step: ${manifest.step.name} (kind ${manifest.step.config.kind})`)
  }
  lines.push(`${manifest.contextDir}/ files:`)
  const entries = Object.entries(manifest.materialized)
  if (entries.length === 0) {
    lines.push('  (none)')
  }
  for (const [relPath, source] of entries) {
    lines.push(
      `  ${relPath} — ${source === 'derived' ? 'derived' : `${source.kind}@${source.rev}`}`,
    )
  }
  return lines
}

export async function runCli(argv: string[], deps: SessionlessCliDeps): Promise<number> {
  try {
    return await dispatch(argv, deps)
  } catch (error) {
    deps.stderr(error instanceof Error ? error.message : String(error))
    return 1
  }
}

async function dispatch(argv: string[], deps: SessionlessCliDeps): Promise<number> {
  const [command, ...rest] = argv
  const { stdout, stderr } = deps
  const helpRequest = recognizeHelpRequest(argv)

  // Help is resolved before every command handler. This keeps both detailed
  // forms byte-identical and prevents config, store, plugin, or session wiring
  // from becoming a prerequisite for documentation.
  if (helpRequest?.kind === 'overview') {
    stdout(renderTopLevelHelp())
    return 0
  }
  if (helpRequest?.kind === 'command') {
    if (helpRequest.command === 'land' || helpRequest.command === 'landings')
      stderr(
        `ab ${helpRequest.command} is deprecated; use ab ${helpRequest.command === 'land' ? 'merge' : 'merges'}`,
      )
    stdout(renderCommandHelp(helpRequest.command))
    return 0
  }

  switch (command) {
    case undefined: {
      stderr(renderTopLevelHelp())
      return 1
    }

    case 'help':
    case '--help':
    case '-h': {
      throw new Error('usage: ab help [command]\n       ab <command> --help')
    }

    case '--version': {
      if (rest.length > 0) throw new Error('usage: ab --version')
      stdout(formatInstalledVersion(await readDistributionIdentity(deps.distributionRoot)))
      return 0
    }

    // init and upgrade run OUTSIDE build sessions (§16.3): they operate on a
    // repo, not a build, so they route before any store/env requirement.
    case 'operator': {
      const usage = 'usage: ab operator dispatcher [human|agent] [--json]'
      const parsed = parseArgs(rest, { json: 'boolean' }, usage)
      if (parsed.positionals[0] !== 'dispatcher' || parsed.positionals.length > 2)
        throw new Error(usage)
      const { abOperatorDispatcher } = await import('./operator-preference')
      await abOperatorDispatcher({
        targetRepo: deps.workspacePath,
        value: parsed.positionals[1],
        json: parsed.flags.get('json') === true,
        env: deps.processEnv ?? process.env,
        stdout,
      })
      return 0
    }
    case 'accounts': {
      const { abAccountsLogin } = await import('./accounts')
      const usage = 'usage: ab accounts login NAME [--local|--project]'
      const parsed = parseArgs(rest, { local: 'boolean', project: 'boolean' }, usage)
      if (
        parsed.positionals.length !== 2 ||
        parsed.positionals[0] !== 'login' ||
        (parsed.flags.get('local') && parsed.flags.get('project'))
      )
        throw new Error(usage)
      await abAccountsLogin(parsed.positionals[1]!, {
        cwd: deps.workspacePath,
        env: deps.processEnv ?? process.env,
        exec: deps.exec ?? spawnExec,
        print: stdout,
        ...(deps.signal ? { signal: deps.signal } : {}),
        ...(parsed.flags.get('local')
          ? { destination: 'local' as const }
          : parsed.flags.get('project')
            ? { destination: 'project' as const }
            : {}),
      })
      return 0
    }
    case 'secrets': {
      const { abSecrets } = await import('./secrets')
      const parsed = parseArgs(
        rest,
        { json: 'boolean' },
        'usage: ab secrets list [--json] | set NAME | remove NAME',
      )
      if (parsed.positionals.length > 2)
        throw new Error('Secrets values must be supplied through stdin')
      await abSecrets(parsed.positionals[0], parsed.positionals[1], {
        cwd: deps.workspacePath,
        env: deps.processEnv ?? process.env,
        exec: deps.exec ?? spawnExec,
        print: stdout,
        json: parsed.flags.get('json') === true,
      })
      return 0
    }
    case 'forge': {
      const { abForgeWebhook } = await import('./forge-webhook')
      const usage = 'usage: ab forge webhook [--rotate]'
      const parsed = parseArgs(rest, { rotate: 'boolean' }, usage)
      if (parsed.positionals.length !== 1 || parsed.positionals[0] !== 'webhook')
        throw new Error(usage)
      await abForgeWebhook({
        cwd: deps.workspacePath,
        env: deps.processEnv ?? process.env,
        exec: deps.exec ?? spawnExec,
        print: stdout,
        rotate: parsed.flags.get('rotate') === true,
      })
      return 0
    }
    case 'connect':
    case 'disconnect': {
      const { abConnect, abDisconnect } = await import('./connect')
      const usage = command === 'connect' ? 'usage: ab connect [url]' : 'usage: ab disconnect'
      const parsed = parseArgs(rest, { tickets: 'boolean', builds: 'boolean' }, usage)
      if (parsed.positionals.length > (command === 'connect' ? 1 : 0)) throw new Error(usage)
      const options = {
        tickets: parsed.flags.get('tickets') === true,
        builds: parsed.flags.get('builds') === true,
        cwd: deps.workspacePath,
        env: deps.processEnv ?? process.env,
        exec: deps.exec ?? spawnExec,
        print: stdout,
        ...(deps.signal ? { signal: deps.signal } : {}),
      }
      if (command === 'connect') await abConnect(parsed.positionals[0], options)
      else await abDisconnect(options)
      return 0
    }
    case 'init': {
      const { abInit } = await import('./init')
      const { validateInitReadiness } = await import('./init-validation')
      const usage = 'usage: ab init [target] [--force | --validate] (§16.3)'
      const removed = [
        '--forge',
        '--ticket-source',
        '--workspace-provider',
        '--role-profile',
        '--no-interactive',
      ].find((flag) => rest.some((arg) => arg === flag || arg.startsWith(`${flag}=`)))
      if (removed !== undefined) {
        throw new Error(
          `${removed} was removed — ab init now installs a neutral skeleton and hands setup to a coding agent. ${usage}`,
        )
      }
      const parsed = parseArgs(rest, { force: 'boolean', validate: 'boolean' }, usage)
      if (parsed.positionals.length > 1) throw new Error(usage)
      if (parsed.flags.has('force') && parsed.flags.has('validate')) {
        throw new Error(`--force and --validate cannot be combined — ${usage}`)
      }
      const targetRepo = parsed.positionals[0] ?? deps.workspacePath
      if (parsed.flags.has('validate')) {
        const env = { ...(deps.processEnv ?? process.env) }
        loadDotEnv(join(targetRepo, '.env'), env)
        if (
          env.VERCEL_OIDC_TOKEN !== undefined &&
          (deps.processEnv ?? process.env).VERCEL_OIDC_TOKEN === undefined
        ) {
          throw new Error(
            'VERCEL_OIDC_TOKEN loaded only from the target .env is unavailable to the Vercel SDK; export it in the launcher environment or configure VERCEL_TOKEN, VERCEL_TEAM_ID, and VERCEL_PROJECT_ID',
          )
        }
        const report = await (deps.initValidation ?? validateInitReadiness)({
          targetRepo,
          env,
          processEnv: deps.processEnv ?? process.env,
          stdout,
          ...(deps.exec !== undefined ? { exec: deps.exec } : {}),
          ...(deps.initRuntimes !== undefined ? { runtimes: deps.initRuntimes } : {}),
          ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
          ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
        })
        return report.exitCode
      }
      const report = await abInit({
        targetRepo,
        force: parsed.flags.has('force'),
        stdout,
        interactive: deps.initInteractive === true,
        ...(deps.initLauncher === undefined ? {} : { launcher: deps.initLauncher }),
        ...(deps.initRuntimes !== undefined ? { runtimes: deps.initRuntimes } : {}),
        env: deps.processEnv ?? process.env,
        ...(deps.signal === undefined ? {} : { signal: deps.signal }),
      })
      return report.exitCode
    }

    case 'upgrade':
    case 'update': {
      const { selfUpdate, SELF_UPDATE_HANDOFF_ENV } = await import('./self-update')
      const {
        cleanupUpgradeCommitContext,
        createUpgradeCommitContext,
        finishUpgradeCommit,
        loadUpgradeCommitContext,
        UPGRADE_COMMIT_CONTEXT_ENV,
      } = await import('./upgrade-commit')
      const { checkUpgradeCompatibility } = await import('./upgrade-compatibility')
      const { withUpgradeProgress } = await import('./upgrade-progress')
      const { abUpgrade } = await import('./upgrade')
      const { upgradeFollowup } = await import('./upgrade-followup')
      const usage =
        'usage: ab upgrade [target] [--no-self-update | --version <semver>] [--no-commit] (§16.3)'
      const parsed = parseArgs(
        rest,
        { 'no-self-update': 'boolean', 'no-commit': 'boolean', version: 'value' },
        usage,
      )
      if (parsed.positionals.length > 1) throw new Error(usage)
      if (parsed.flags.has('no-self-update') && parsed.flags.has('version')) {
        throw new Error(`--no-self-update and --version cannot be combined — ${usage}`)
      }
      const targetRepo = parsed.positionals[0] ?? deps.workspacePath
      const noCommit = parsed.flags.has('no-commit')
      const compatibilityWarnings = new Set<string>()
      const upgradeStderr = (line: string): void => {
        if (line.startsWith('warning:')) {
          if (compatibilityWarnings.has(line)) return
          compatibilityWarnings.add(line)
        }
        stderr(line)
      }
      const handoff = deps.processEnv?.[SELF_UPDATE_HANDOFF_ENV] === '1'
      let commitContext: UpgradeCommitContext | undefined
      if (!noCommit) {
        const handoffPath = handoff ? deps.processEnv?.[UPGRADE_COMMIT_CONTEXT_ENV] : undefined
        if (handoff && handoffPath === undefined) {
          stderr(
            'ab upgrade did not commit: automatic commit suppressed for cross-version compatibility because the parent binary did not provide a pre-self-update Git baseline; all upgrade-owned changes remain uncommitted for the operator',
          )
        } else {
          try {
            commitContext =
              handoffPath === undefined
                ? await createUpgradeCommitContext(targetRepo)
                : await loadUpgradeCommitContext(handoffPath, targetRepo)
          } catch (error) {
            stderr(
              `ab upgrade did not commit: could not capture or restore the pre-upgrade Git baseline: ${
                error instanceof Error ? error.message : String(error)
              }`,
            )
          }
        }
      }

      try {
        if (!parsed.flags.has('no-self-update') && !handoff) {
          const update = await (deps.selfUpdate ?? selfUpdate)({
            targetRepo,
            compatibilityFetch: deps.compatibilityFetch,
            stdout,
            stderr: upgradeStderr,
            env: deps.processEnv ?? process.env,
            noCommit: noCommit || commitContext === undefined,
            ...(commitContext === undefined
              ? {}
              : { upgradeCommitContextPath: commitContext.path }),
            ...(deps.distributionRoot === undefined ? {} : { distRoot: deps.distributionRoot }),
            ...(deps.selfUpdateCommand === undefined ? {} : { command: deps.selfUpdateCommand }),
            ...(stringFlag(parsed, 'version') === undefined
              ? {}
              : { version: stringFlag(parsed, 'version') }),
          })
          if (update.kind === 'handoff') return update.exitCode
          if (update.kind === 'failed') return 1
        }
        await checkUpgradeCompatibility({
          targetRepo,
          distRoot: deps.distributionRoot,
          env: deps.processEnv,
          stderr: upgradeStderr,
          fetch: deps.compatibilityFetch,
        })
        const resolverFactory = deps.upgradeResolverFactory
        let resolver: ResolveConflict | undefined
        const resolveConflict: ResolveConflict | undefined =
          resolverFactory === undefined
            ? undefined
            : async (input, options) => {
                // Factory/config/runtime work is lazy: a clean upgrade never
                // needs agent infrastructure. Throws are caught per skill by
                // abUpgrade and become the byte-preserving conflicted outcome.
                resolver ??= resolverFactory({
                  targetRepo,
                  env: deps.processEnv ?? {},
                })
                return resolver(input, options)
              }
        const progressResolver =
          resolveConflict === undefined || deps.terminal === undefined
            ? resolveConflict
            : withUpgradeProgress(resolveConflict, {
                terminal: deps.terminal,
                input: deps.input ?? { start: () => () => {} },
              })
        const report = await abUpgrade({
          targetRepo,
          env: deps.processEnv,
          openStore: deps.openStore,
          stdout,
          ...(deps.distributionRoot !== undefined ? { distRoot: deps.distributionRoot } : {}),
          ...(deps.exec !== undefined ? { exec: deps.exec } : {}),
          ...(progressResolver !== undefined ? { resolveConflict: progressResolver } : {}),
        })
        if (commitContext !== undefined) {
          await finishUpgradeCommit(commitContext, report, { stdout, stderr })
        }
        if (report.exitCode === 0) {
          try {
            stdout(await upgradeFollowup(targetRepo))
          } catch {
            stderr(
              'Could not determine automatic dispatcher upgrade policy; inspect autobuild.toml.',
            )
          }
        }
        return report.exitCode
      } finally {
        if (commitContext !== undefined) await cleanupUpgradeCommitContext(commitContext)
      }
    }

    // Ticket grooming runs OUTSIDE build sessions (§8.8): command-scoped flag
    // declarations and one configured-source seam own every pre-build operation.
    case 'ticket': {
      const { abTicket } = await import('./ticket')
      if (deps.exec === undefined) {
        throw new Error("'ab ticket' needs an exec seam — this is a wiring bug in the ab binary")
      }
      await abTicket(rest, {
        signal: deps.signal,
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        stderr,
      })
      return 0
    }

    // dispatch runs OUTSIDE build sessions (§3.3, §12): it serves a repo, not
    // a build, so it routes before any store/env requirement and does its own
    // heavy wiring (like ticket create). One dispatcher per repo (§12).
    case 'dispatch': {
      const { abDispatch } = await import('./dispatch')
      const {
        viewer,
        takeover,
        dispatchedBy,
        once,
        plain,
        intake,
        defaultAutoMerge,
        intervalMs,
        storeRef,
        repository,
        web,
      } = parseDispatchArgs(rest, deps.processEnv ?? {})
      if (deps.exec === undefined) {
        throw new Error("'ab dispatch' needs an exec seam — this is a wiring bug in the ab binary")
      }
      await abDispatch({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        stderr,
        viewer,
        takeover,
        ...(dispatchedBy !== undefined ? { dispatchedBy } : {}),
        once,
        plain,
        ...(intake !== undefined ? { intake } : {}),
        ...(defaultAutoMerge !== undefined ? { defaultAutoMerge } : {}),
        ...(intervalMs !== undefined ? { intervalMs } : {}),
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(repository !== undefined && repository !== '' ? { repository } : {}),
        ...(web !== undefined ? { web } : {}),
        ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
        ...(deps.terminal !== undefined ? { terminal: deps.terminal } : {}),
        ...(deps.input !== undefined ? { input: deps.input } : {}),
        ...(deps.resolveDashboardRenderer !== undefined
          ? { resolveDashboardRenderer: deps.resolveDashboardRenderer }
          : {}),
      })
      return 0
    }

    case 'plugin': {
      const { abPlugin } = await import('./plugin')
      if (deps.exec === undefined) {
        throw new Error("'ab plugin' needs an exec seam — this is a wiring bug in the ab binary")
      }
      return await abPlugin(rest, {
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        stderr,
        ...(deps.pluginSubprocess !== undefined ? { subprocess: deps.pluginSubprocess } : {}),
      })
    }

    // models runs OUTSIDE build sessions (§9): it lists Pi's model catalog so a
    // human can find the provider-qualified id to paste into autobuild.toml. No
    // store needed — the local Pi CLI is behind an injectable catalog seam.
    case 'models': {
      const { abModels } = await import('./models')
      const usage = 'usage: ab models [query] [--available] (§9)'
      const parsed = parseArgs(rest, { available: 'boolean' }, usage)
      await abModels({
        ...(parsed.positionals.length > 0 ? { query: parsed.positionals.join(' ') } : {}),
        availableOnly: parsed.flags.has('available'),
        stdout,
      })
      return 0
    }

    // Read-only status commands run OUTSIDE build sessions (§16.3) like
    // dispatch: they resolve their own store (--store > AB_STORE > default).
    case 'repository': {
      const { abForgeClear } = await import('./forge-clear')
      const { abRepositoryStatus } = await import('./repository-status')
      const usage = 'usage: ab repository status [--json] [--store <ref>] (§8.2)'
      const [sub, ...more] = rest
      if (sub === 'forge-clear') {
        const clearUsage =
          'usage: ab repository forge-clear --forge <name> --reason <text> [--json] [--store <ref>]'
        const parsed = parseArgs(
          more,
          { forge: 'value', reason: 'value', json: 'boolean', store: 'value' },
          clearUsage,
        )
        const forge = stringFlag(parsed, 'forge')
        const reason = stringFlag(parsed, 'reason')
        if (parsed.positionals.length || !forge?.trim() || !reason?.trim())
          throw new Error(clearUsage)
        if (!deps.exec) throw new Error('repository forge-clear requires an exec seam')
        const storeRef = stringFlag(parsed, 'store')
        await abForgeClear({
          targetRepo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec,
          stdout,
          forge,
          reason,
          json: parsed.flags.has('json'),
          ...(storeRef !== undefined ? { storeRef } : {}),
          ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        })
        return 0
      }
      if (sub !== 'status') throw new Error(usage)
      const parsed = parseArgs(more, { json: 'boolean', store: 'value' }, usage)
      if (parsed.positionals.length > 0) throw new Error(usage)
      if (deps.exec === undefined) {
        throw new Error(
          "'ab repository status' needs an exec seam — this is a wiring bug in the ab binary",
        )
      }
      const storeRef = stringFlag(parsed, 'store')
      await abRepositoryStatus({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        json: parsed.flags.has('json'),
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
      })
      return 0
    }

    case 'merges':
    case 'landings': {
      const { abLandings } = await import('./landings')
      if (command === 'landings') stderr('ab landings is deprecated; use ab merges')
      const usage = 'usage: ab merges [--json] [--store <ref>]'
      const parsed = parseArgs(rest, { json: 'boolean', store: 'value' }, usage)
      if (parsed.positionals.length) throw new Error(usage)
      if (!deps.exec) throw new Error('ab merges needs an exec seam')
      await abLandings({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        json: parsed.flags.has('json'),
        storeRef: stringFlag(parsed, 'store'),
        openStore: deps.openStore,
      })
      return 0
    }

    case 'builds': {
      const { abBuilds, statusColor } = await import('./status')
      const usage = 'usage: ab builds [--queued] [--all] [--json] [--store <ref>] (§8.2)'
      const parsed = parseArgs(
        rest,
        { queued: 'boolean', all: 'boolean', json: 'boolean', store: 'value' },
        usage,
      )
      if (parsed.positionals.length > 0) throw new Error(usage)
      const storeRef = stringFlag(parsed, 'store')
      if (deps.exec === undefined) {
        throw new Error("'ab builds' needs an exec seam — this is a wiring bug in the ab binary")
      }
      await abBuilds({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        queued: parsed.flags.has('queued'),
        all: parsed.flags.has('all'),
        json: parsed.flags.has('json'),
        color: statusColor(deps.terminal, parsed.flags.has('json')),
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        ...(deps.clock !== undefined ? { now: deps.clock } : {}),
      })
      return 0
    }

    case 'mcp': {
      const { abMcp, AB_MCP_USAGE } = await import('./mcp')
      const parsed = parseArgs(rest, { store: 'value', repo: 'value' }, AB_MCP_USAGE)
      if (parsed.positionals.length > 0) throw new Error(AB_MCP_USAGE)
      if (deps.exec === undefined) {
        throw new Error("'ab mcp' needs an exec seam — this is a wiring bug in the ab binary")
      }
      const storeRef = stringFlag(parsed, 'store')
      const repo = stringFlag(parsed, 'repo')
      return await abMcp({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        stderr,
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(repo !== undefined ? { repo } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        ...(deps.clock !== undefined ? { clock: deps.clock } : {}),
      })
    }

    case 'build': {
      const { abBuildAssetGet, abBuildStatus, statusColor } = await import('./status')
      const usage =
        'usage: ab build status <slug> [--events <n>] [--json] [--store <ref>] (§8.2)\n' +
        '       ab build asset get <slug> <kind> <name> <dest> [--rev <n>] [--json] [--store <ref>] (§8.8)'
      const [sub, ...more] = rest
      if (sub === 'asset') {
        const [action, ...assetArgs] = more
        if (action !== 'get') throw new Error(usage)
        const assetParsed = parseArgs(
          assetArgs,
          { rev: 'value', json: 'boolean', store: 'value' },
          usage,
        )
        const [slug, kind, name, dest, ...extra] = assetParsed.positionals
        if (!slug || !kind || !name || !dest || extra.length > 0) throw new Error(usage)
        const rawRev = stringFlag(assetParsed, 'rev')
        if (rawRev !== undefined && !/^\d+$/.test(rawRev)) {
          throw new Error(`--rev must be a nonnegative integer, got "${rawRev}" — ${usage}`)
        }
        const assetStore = stringFlag(assetParsed, 'store')
        if (deps.exec === undefined) {
          throw new Error("'ab build' needs an exec seam — this is a wiring bug in the ab binary")
        }
        await abBuildAssetGet({
          targetRepo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec,
          stdout,
          slug,
          kind,
          name,
          dest,
          json: assetParsed.flags.has('json'),
          ...(rawRev !== undefined ? { rev: Number(rawRev) } : {}),
          ...(assetStore !== undefined ? { storeRef: assetStore } : {}),
          ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        })
        return 0
      }
      if (sub !== 'status') {
        throw new Error(usage)
      }
      const parsed = parseArgs(more, { events: 'value', json: 'boolean', store: 'value' }, usage)
      const [slug] = parsed.positionals
      if (slug === undefined || parsed.positionals.length !== 1) {
        throw new Error(usage)
      }
      const eventCount = stringFlag(parsed, 'events')
      let events: number | undefined
      if (eventCount !== undefined) {
        const count = Number(eventCount)
        if (!Number.isInteger(count) || count <= 0) {
          throw new Error(`--events requires a positive integer, got "${eventCount}" — ${usage}`)
        }
        events = count
      }
      const storeRef = stringFlag(parsed, 'store')
      if (deps.exec === undefined) {
        throw new Error("'ab build' needs an exec seam — this is a wiring bug in the ab binary")
      }
      await abBuildStatus({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        slug,
        json: parsed.flags.has('json'),
        color: statusColor(deps.terminal, parsed.flags.has('json')),
        ...(events !== undefined ? { events } : {}),
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        ...(deps.clock !== undefined ? { now: deps.clock } : {}),
      })
      return 0
    }

    // Read-only streaming runs OUTSIDE build sessions (§16.3) like the other
    // status commands: it resolves its own store (--store > AB_STORE > default)
    // and honors a complete ambient identity as a scope restriction (watch.ts).
    case 'watch': {
      const { abWatch, WATCH_USAGE } = await import('./watch')
      const parsed = parseArgs(
        rest,
        {
          repository: 'boolean',
          operator: 'boolean',
          event: 'multi',
          since: 'value',
          timeout: 'value',
          interval: 'value',
          count: 'value',
          json: 'boolean',
          store: 'value',
        },
        WATCH_USAGE,
      )
      const countFlag = stringFlag(parsed, 'count')
      let count: number | undefined
      if (countFlag !== undefined) {
        const parsedCount = Number(countFlag)
        if (!Number.isInteger(parsedCount) || parsedCount <= 0) {
          throw new Error(
            `--count requires a positive integer, got "${countFlag}" — ${WATCH_USAGE}`,
          )
        }
        count = parsedCount
      }
      const storeRef = stringFlag(parsed, 'store')
      if (deps.exec === undefined) {
        throw new Error("'ab watch' needs an exec seam — this is a wiring bug in the ab binary")
      }
      await abWatch({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        ...(deps.flushStdout ? { flushStdout: deps.flushStdout } : {}),
        stderr,
        slugs: parsed.positionals,
        repository: parsed.flags.has('repository'),
        operator: parsed.flags.has('operator'),
        events: multiFlag(parsed, 'event'),
        since: stringFlag(parsed, 'since'),
        timeout: stringFlag(parsed, 'timeout'),
        interval: stringFlag(parsed, 'interval'),
        ...(count !== undefined ? { count } : {}),
        json: parsed.flags.has('json'),
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        ...(deps.clock !== undefined ? { now: deps.clock } : {}),
        ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
      })
      return 0
    }

    // The read-only web UI: store-only like `ab watch`, it appends nothing,
    // takes no lease and registers no presence. Serves until SIGINT, SIGTERM
    // or SIGHUP. `ab web status` reads only Git metadata, config and the local
    // runtime records: no store, no network.
    case 'web': {
      const { abWeb, parseWebCommand } = await import('./web')
      const parsed = parseWebCommand(rest)
      if (deps.exec === undefined) {
        throw new Error("'ab web' needs an exec seam — this is a wiring bug in the ab binary")
      }
      if (parsed.command === 'status') {
        const { abWebStatus } = await import('./web-runtime')
        await abWebStatus({
          targetRepo: deps.workspacePath,
          exec: deps.exec,
          env: deps.processEnv ?? {},
          json: parsed.json,
          stdout,
          ...(parsed.storeRef !== undefined ? { storeRef: parsed.storeRef } : {}),
        })
        return 0
      }
      await abWeb({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        stderr,
        port: parsed.port,
        ...(parsed.host !== undefined ? { host: parsed.host } : {}),
        json: parsed.json,
        ...(parsed.storeRef !== undefined ? { storeRef: parsed.storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
      })
      return 0
    }

    // Read-only blocking runs OUTSIDE build sessions (§16.3) exactly like
    // `ab watch`: it resolves its own store and honors a complete ambient
    // identity as a scope restriction. Exit codes 0/2/3/4 are the command's
    // contract (wait.ts); thrown usage errors exit 1 via runCli.
    case 'wait': {
      const { abWait, WAIT_USAGE } = await import('./wait')
      const parsed = parseArgs(
        rest,
        {
          for: 'multi',
          event: 'multi',
          since: 'value',
          timeout: 'value',
          interval: 'value',
          json: 'boolean',
          store: 'value',
        },
        WAIT_USAGE,
      )
      if (multiFlag(parsed, 'for').length === 0 && multiFlag(parsed, 'event').length === 0) {
        throw new Error(WAIT_USAGE)
      }
      const storeRef = stringFlag(parsed, 'store')
      if (deps.exec === undefined) {
        throw new Error("'ab wait' needs an exec seam — this is a wiring bug in the ab binary")
      }
      return await abWait({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec: deps.exec,
        stdout,
        stderr,
        slugs: parsed.positionals,
        forValues: multiFlag(parsed, 'for'),
        events: multiFlag(parsed, 'event'),
        since: stringFlag(parsed, 'since'),
        timeout: stringFlag(parsed, 'timeout'),
        interval: stringFlag(parsed, 'interval'),
        json: parsed.flags.has('json'),
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        ...(deps.clock !== undefined ? { now: deps.clock } : {}),
        ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
      })
    }

    case 'restack': {
      const { withSessionlessStore } = await import('./store-opening')
      const { requestNodeRestack } = await import('../operator/restack')
      const usage = 'usage: ab restack <node> [--store <ref>]'
      const parsed = parseArgs(rest, { store: 'value' }, usage)
      if (parsed.positionals.length !== 1) throw new Error(usage)
      if (
        deps.processEnv?.AB_SESSION?.trim() &&
        deps.processEnv?.AB_BUILD?.trim() === parsed.positionals[0]
      )
        throw new Error(
          'cannot restack a node from its own phase session (AB_SESSION/AB_BUILD conflict)',
        )
      if (!deps.exec) throw new Error('restack requires an exec seam')
      const result = await withSessionlessStore(
        {
          targetRepo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec,
          ...(stringFlag(parsed, 'store') ? { storeRef: stringFlag(parsed, 'store') } : {}),
          ...(deps.openStore ? { openStore: deps.openStore } : {}),
        },
        ({ store, repo }) =>
          requestNodeRestack({
            store,
            repo,
            slug: parsed.positionals[0]!,
            user: deps.processEnv?.USER?.trim() || deps.processEnv?.USERNAME?.trim() || 'operator',
          }),
      )
      deps.stdout(
        `restack requested for ${result.slug}${result.waiting ? '; waiting for normal safety gates' : ''}`,
      )
      return 0
    }

    case 'objective': {
      const {
        OBJECTIVE_FLAGS,
        OBJECTIVE_USAGE,
        objectiveChangesFromFlags,
        objectiveStopFromFlags,
        objectiveSettleFromFlags,
        renderObjective,
      } = await import('./objective')
      const { withSessionlessStore } = await import('./store-opening')
      const { reviseObjective, settleUnmeasuredAttempt, showObjective, stopObjective } =
        await import('../operator/optimization')
      const parsed = parseArgs(rest, OBJECTIVE_FLAGS, OBJECTIVE_USAGE)
      if (parsed.positionals.length !== 1) throw new Error(OBJECTIVE_USAGE)
      const slug = parsed.positionals[0]!
      const stopping = objectiveStopFromFlags(parsed)
      const settling = objectiveSettleFromFlags(parsed)
      const changes = objectiveChangesFromFlags(parsed)
      const revising = Object.keys(changes).length > 0
      if (
        settling !== undefined &&
        deps.processEnv?.AB_SESSION?.trim() &&
        deps.processEnv?.AB_BUILD?.trim() === slug
      )
        throw new Error(
          "cannot settle an optimization node's attempt from its own phase session (AB_SESSION/AB_BUILD conflict)",
        )
      if (
        stopping !== undefined &&
        deps.processEnv?.AB_SESSION?.trim() &&
        deps.processEnv?.AB_BUILD?.trim() === slug
      )
        throw new Error(
          'cannot stop an optimization node from its own phase session (AB_SESSION/AB_BUILD conflict)',
        )
      if (
        revising &&
        deps.processEnv?.AB_SESSION?.trim() &&
        deps.processEnv?.AB_BUILD?.trim() === slug
      )
        throw new Error(
          'cannot revise a node objective from its own phase session (AB_SESSION/AB_BUILD conflict)',
        )
      if (!deps.exec) throw new Error('objective requires an exec seam')
      const view = await withSessionlessStore(
        {
          targetRepo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec,
          ...(stringFlag(parsed, 'store') ? { storeRef: stringFlag(parsed, 'store') } : {}),
          ...(deps.openStore ? { openStore: deps.openStore } : {}),
        },
        async ({ store, repo }) => {
          const user =
            deps.processEnv?.USER?.trim() || deps.processEnv?.USERNAME?.trim() || 'operator'
          if (stopping !== undefined) await stopObjective({ store, repo, slug, user, ...stopping })
          else if (settling !== undefined)
            await settleUnmeasuredAttempt({ store, repo, slug, user, ...settling })
          else if (revising)
            await reviseObjective({
              store,
              repo,
              slug,
              changes: changes as ObjectiveChanges,
              user,
            })
          return showObjective({ store, repo, slug, now: new Date() })
        },
      )
      if (parsed.flags.get('json') === true) deps.stdout(JSON.stringify(view, null, 2))
      else deps.stdout(renderObjective(view).join('\n'))
      return 0
    }

    case 'start': {
      const { openTicketSource } = await import('./ticket')
      const { abTicketStart } = await import('./ticket-start')
      const { parseStartPriorityFlag } = await import('../ports/tickets/priority')
      const usage =
        'usage: ab start <ticket-id> [--priority manual|urgent|high|normal|low] [--cancel] [--json] [--store <ref>]'
      const parsed = parseArgs(
        rest,
        { cancel: 'boolean', json: 'boolean', priority: 'value', store: 'value' },
        usage,
      )
      if (parsed.positionals.length !== 1 || !parsed.positionals[0]!.trim()) throw new Error(usage)
      const priorityFlag = stringFlag(parsed, 'priority')
      const startPriority =
        priorityFlag !== undefined ? parseStartPriorityFlag(priorityFlag) : undefined
      if (startPriority !== undefined && parsed.flags.has('cancel'))
        throw new Error('ab start: --priority applies to a request, not to --cancel')
      if (deps.exec === undefined) throw new Error('ab start requires an exec seam')
      const storeRef = stringFlag(parsed, 'store')
      const exec = deps.exec
      await abTicketStart({
        targetRepo: deps.workspacePath,
        env: deps.processEnv ?? {},
        exec,
        stdout,
        id: parsed.positionals[0]!,
        cancel: parsed.flags.has('cancel'),
        ...(startPriority !== undefined ? { priority: startPriority } : {}),
        json: parsed.flags.has('json'),
        ticketSource: async () =>
          (
            await openTicketSource(
              {
                targetRepo: deps.workspacePath,
                env: deps.processEnv ?? {},
                exec,
                stdout,
                ...(storeRef !== undefined ? { storeRef } : {}),
              },
              'ab start',
            )
          ).source,
        ...(storeRef !== undefined ? { storeRef } : {}),
        ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
      })
      return 0
    }

    case 'abort': {
      const { abortDestinationSchema } = await import('../events/payloads')
      const usage = 'usage: ab abort <slug> [--to triage|ready] [--reason <text>] [--store <ref>]'
      const parsed = parseArgs(rest, { store: 'value', to: 'value', reason: 'value' }, usage)
      if (parsed.positionals.length !== 1) throw new Error(usage)
      const to = stringFlag(parsed, 'to')
      const destination = abortDestinationSchema.safeParse(to)
      if (to !== undefined && !destination.success)
        throw new Error(
          `--to must be one of: ${abortDestinationSchema.options.join(', ')} — ${usage}`,
        )
      const reason = stringFlag(parsed, 'reason')
      await runBuildControl(
        deps,
        parsed.positionals[0]!,
        {
          kind: 'abort',
          ...(destination.success ? { to: destination.data } : {}),
          ...(reason !== undefined ? { reason } : {}),
        },
        stringFlag(parsed, 'store'),
      )
      return 0
    }

    case 'priority': {
      const { parseBuildPriorityFlag } = await import('../ports/tickets/priority')
      const usage = 'usage: ab priority <slug> urgent|high|normal|low [--store <ref>]'
      const parsed = parseArgs(rest, { store: 'value' }, usage)
      if (parsed.positionals.length !== 2) throw new Error(usage)
      const priority = parseBuildPriorityFlag(parsed.positionals[1]!, 'priority')
      await runBuildControl(
        deps,
        parsed.positionals[0]!,
        { kind: 'priority', priority },
        stringFlag(parsed, 'store'),
      )
      return 0
    }

    case 'pause':
    case 'resume': {
      const usage = `usage: ab ${command} <slug> | --all [--store <ref>] [--json]`
      const parsed = parseArgs(rest, { store: 'value', all: 'boolean', json: 'boolean' }, usage)
      const all = parsed.flags.has('all')
      const json = parsed.flags.has('json')
      const storeRef = stringFlag(parsed, 'store')
      if (json && !all) throw new Error(`--json requires --all — ${usage}`)
      if (all && parsed.positionals.length > 0) {
        throw new Error(`--all takes no build slug — ${usage}`)
      }
      if (all) {
        return runBulkControl(deps, command, {
          json,
          ...(storeRef !== undefined ? { storeRef } : {}),
        })
      }
      if (parsed.positionals.length !== 1) throw new Error(usage)
      await runBuildControl(deps, parsed.positionals[0]!, { kind: command }, storeRef)
      return 0
    }

    case 'hold':
    case 'merge':
    case 'land': {
      const { parseConsentHead } = await import('./build-control')
      if (command === 'land') stderr('ab land is deprecated; use ab merge')
      if (command === 'hold') {
        const usage = 'usage: ab hold <slug> [--reason <text>] [--store <ref>]'
        const parsed = parseArgs(rest, { store: 'value', reason: 'value' }, usage)
        if (parsed.positionals.length !== 1) throw new Error(usage)
        const reason = stringFlag(parsed, 'reason')
        await runBuildControl(
          deps,
          parsed.positionals[0]!,
          { kind: 'hold', ...(reason !== undefined ? { reason } : {}) },
          stringFlag(parsed, 'store'),
        )
        return 0
      }
      const usage = `usage: ab ${command} <slug> [--head <sha>] [--store <ref>]`
      const parsed = parseArgs(rest, { store: 'value', head: 'value' }, usage)
      if (parsed.positionals.length !== 1) throw new Error(usage)
      const headFlag = stringFlag(parsed, 'head')
      const head = headFlag === undefined ? undefined : parseConsentHead(headFlag)
      if (headFlag !== undefined && head === undefined)
        throw new Error(`--head must be a nonblank commit SHA — ${usage}`)
      await runBuildControl(
        deps,
        parsed.positionals[0]!,
        head === undefined ? { kind: 'land' } : { kind: 'land', head },
        stringFlag(parsed, 'store'),
      )
      return 0
    }
    case 'auto-merge':
      throw new Error('ab auto-merge is retired; use ab hold, ab merge, and [[merge]] policy')

    case 'answer': {
      const usage =
        'usage: ab answer <slug> [<text>] [--review-round-ceiling <n> | --dismiss | --revise-spec <file> | --revise-spec-from-ticket | --accept-target] [--store <ref>]'
      const parsed = parseArgs(
        rest,
        {
          store: 'value',
          dismiss: 'boolean',
          'accept-target': 'boolean',
          'revise-spec': 'value',
          'revise-spec-from-ticket': 'boolean',
          'review-round-ceiling': 'value',
        },
        usage,
      )
      const [slug, ...text] = parsed.positionals
      if (slug === undefined) throw new Error(usage)
      const resolutionFlags = [
        parsed.flags.has('dismiss'),
        parsed.flags.has('revise-spec'),
        parsed.flags.has('revise-spec-from-ticket'),
        parsed.flags.has('accept-target'),
      ].filter(Boolean).length
      if (resolutionFlags > 1) throw new Error(`resolution flags are mutually exclusive — ${usage}`)
      const answer = text.join(' ')
      const storeRef = stringFlag(parsed, 'store')
      const specPath = stringFlag(parsed, 'revise-spec')
      const ceilingFlag = stringFlag(parsed, 'review-round-ceiling')
      let reviewRoundCeiling: number | undefined
      if (ceilingFlag !== undefined) {
        const parsedCeiling = Number(ceilingFlag)
        if (!Number.isInteger(parsedCeiling) || parsedCeiling <= 0) {
          throw new Error(
            `--review-round-ceiling requires a positive integer, got "${ceilingFlag}" — ${usage}`,
          )
        }
        if (specPath !== undefined || parsed.flags.has('revise-spec-from-ticket')) {
          throw new Error(
            'cannot combine --review-round-ceiling with a spec revision: revision resets the loop round budget on its own',
          )
        }
        if (parsed.flags.has('dismiss')) {
          throw new Error(
            'cannot combine --review-round-ceiling with --dismiss; use guidance or a bare retry to answer the review-round-limit escalation',
          )
        }
        if (parsed.flags.has('accept-target')) {
          throw new Error(
            'cannot combine --review-round-ceiling with --accept-target; it answers only a target-rewritten escalation',
          )
        }
        reviewRoundCeiling = parsedCeiling
      }
      const resolve = parsed.flags.has('dismiss')
        ? ({ kind: 'dismiss-finding' } as const)
        : parsed.flags.has('accept-target')
          ? ({ kind: 'accept-target' } as const)
          : specPath !== undefined
            ? ({ kind: 'revise-spec', body: suppliedSpecBody(specPath) } as const)
            : parsed.flags.has('revise-spec-from-ticket')
              ? ({ kind: 'revise-spec', body: { kind: 'ticket' } } as const)
              : undefined
      const readers =
        resolve?.kind === 'revise-spec' && resolve.body.kind === 'ticket'
          ? ticketSpecReaders(deps, slug, storeRef, 'ab answer --revise-spec-from-ticket')
          : undefined
      await runBuildControl(
        deps,
        slug,
        {
          kind: 'answer',
          ...(answer !== '' ? { text: answer } : {}),
          ...(resolve !== undefined ? { resolve } : {}),
          ...(reviewRoundCeiling !== undefined ? { reviewRoundCeiling } : {}),
        },
        storeRef,
        readers?.readTicketBody,
        readers?.prepareTicketAssets,
      )
      return 0
    }

    case 'reopen': {
      const usage =
        'usage: ab reopen <slug> [--feedback <text>] [--revise-spec <file> | --revise-spec-from-ticket] [--store <ref>]'
      const parsed = parseArgs(
        rest,
        {
          store: 'value',
          feedback: 'value',
          'revise-spec': 'value',
          'revise-spec-from-ticket': 'boolean',
        },
        usage,
      )
      if (parsed.positionals.length !== 1) throw new Error(usage)
      const slug = parsed.positionals[0]!
      const storeRef = stringFlag(parsed, 'store')
      const specPath = stringFlag(parsed, 'revise-spec')
      const fromTicket = parsed.flags.has('revise-spec-from-ticket')
      if (specPath !== undefined && fromTicket)
        throw new Error(
          `--revise-spec and --revise-spec-from-ticket are mutually exclusive — ${usage}`,
        )
      const feedback = stringFlag(parsed, 'feedback')
      if (feedback !== undefined && feedback.trim() === '')
        throw new Error(`--feedback must not be blank — ${usage}`)
      if (feedback === undefined && specPath === undefined && !fromTicket)
        throw new Error(`a reopen needs --feedback, a spec revision, or both — ${usage}`)
      const reviseSpec =
        specPath !== undefined
          ? suppliedSpecBody(specPath)
          : fromTicket
            ? ({ kind: 'ticket' } as const)
            : undefined
      const readers = fromTicket
        ? ticketSpecReaders(deps, slug, storeRef, 'ab reopen --revise-spec-from-ticket')
        : undefined
      await runBuildControl(
        deps,
        slug,
        {
          kind: 'reopen',
          ...(feedback !== undefined ? { feedback } : {}),
          ...(reviseSpec !== undefined ? { reviseSpec } : {}),
        },
        storeRef,
        readers?.readTicketBody,
        readers?.prepareTicketAssets,
      )
      return 0
    }

    case 'harvest': {
      const { abHarvestStatus, buildHarvestContext, submitHarvestProposals, submitHarvestVerdict } =
        await import('./harvest')
      const [sub, ...more] = rest
      if (sub === 'status') {
        const usage = 'usage: ab harvest status [--events <n>] [--json] [--store <ref>]'
        const parsed = parseArgs(more, { events: 'value', json: 'boolean', store: 'value' }, usage)
        if (parsed.positionals.length > 0) throw new Error(usage)
        const eventCount = stringFlag(parsed, 'events')
        let events: number | undefined
        if (eventCount !== undefined) {
          const count = Number(eventCount)
          if (!Number.isInteger(count) || count <= 0) {
            throw new Error(`--events requires a positive integer — ${usage}`)
          }
          events = count
        }
        const storeRef = stringFlag(parsed, 'store')
        if (deps.exec === undefined) {
          throw new Error(
            "'ab harvest status' needs an exec seam — this is a wiring bug in the ab binary",
          )
        }
        await abHarvestStatus({
          repo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec,
          stdout,
          json: parsed.flags.has('json'),
          ...(events !== undefined ? { events } : {}),
          ...(storeRef !== undefined ? { storeRef } : {}),
        })
        return 0
      }
      if (sub === 'context') {
        const usage = 'usage: ab harvest context [--json]'
        const parsed = parseArgs(more, { json: 'boolean' }, usage)
        if (parsed.positionals.length > 0) throw new Error(usage)
        const manifest = await buildHarvestContext(requireHarvestSession('context', deps))
        if (parsed.flags.get('json') === true) {
          stdout(JSON.stringify(manifest, null, 2))
        } else {
          stdout(
            `harvest context materialized for ${manifest.run} — ${manifest.phase}@${manifest.round}`,
          )
          stdout(`required deposit: ${manifest.required.join(', ')}`)
          for (const file of manifest.materialized) stdout(`  .ab/${file}`)
        }
        return 0
      }
      if (sub === 'submit') {
        const usage = 'usage: ab harvest submit <proposals.json>'
        const parsed = parseArgs(more, {}, usage)
        const [file] = parsed.positionals
        if (file === undefined || parsed.positionals.length !== 1) {
          throw new Error(usage)
        }
        const event = await submitHarvestProposals(requireHarvestSession('submit', deps), file)
        stdout(`${event.type} recorded (repo seq ${event.seq})`)
        return 0
      }
      if (sub === 'verdict') {
        const usage =
          'usage: ab harvest verdict <approve|revise|escalate> --notes <file> ' +
          '[--findings <json>] [--reason <text>]'
        const parsed = parseArgs(
          more,
          { notes: 'value', findings: 'value', reason: 'value' },
          usage,
        )
        const [kind] = parsed.positionals
        const notes = stringFlag(parsed, 'notes')
        if (kind === undefined || parsed.positionals.length !== 1 || notes === undefined) {
          throw new Error(usage)
        }
        const event = await submitHarvestVerdict(requireHarvestSession('verdict', deps), {
          verdict: kind,
          notes,
          ...(stringFlag(parsed, 'findings') !== undefined
            ? { findings: stringFlag(parsed, 'findings')! }
            : {}),
          ...(stringFlag(parsed, 'reason') !== undefined
            ? { reason: stringFlag(parsed, 'reason')! }
            : {}),
        })
        stdout(`${event.type} recorded (repo seq ${event.seq})`)
        return 0
      }
      throw new Error('usage: ab harvest <status|context|submit|verdict> …')
    }

    case 'judge': {
      const { runJudgeCommand } = await import('./judge')
      return runJudgeCommand(
        rest,
        {
          workspacePath: deps.workspacePath,
          ...(deps.store !== undefined ? { store: deps.store } : {}),
          ...(deps.judgeEnv !== undefined ? { judgeEnv: deps.judgeEnv } : {}),
          ...(deps.judgeRedact !== undefined ? { redact: deps.judgeRedact } : {}),
        },
        stdout,
      )
    }

    case 'context': {
      const { buildContext } = await import('./context')
      const session = requireSession(command, deps)
      const usage = 'usage: ab context [--json]'
      const parsed = parseArgs(rest, { json: 'boolean' }, usage)
      if (parsed.positionals.length > 0) throw new Error(usage)
      const manifest = await buildContext(session)
      if (parsed.flags.get('json') === true) {
        stdout(JSON.stringify(manifest, null, 2))
      } else {
        for (const line of renderManifest(manifest)) stdout(line)
      }
      return 0
    }

    case 'artifact': {
      const { artifactDownload, artifactDownloadStream, artifactGet, artifactPut } = await import(
        './artifact'
      )
      const { readBuildFacts } = await import('../store/reduced-reads')
      const { preparePrAttachments } = await import('./pr-attachments')
      const [sub, ...more] = rest
      if (sub === 'download') {
        const usage =
          'usage: ab artifact download <build> <kind>[@rev] --output <file> [--store <ref>] (§8.2)'
        const parsed = parseArgs(more, { output: 'value', store: 'value' }, usage)
        const [first, second] = parsed.positionals
        const outputPath = stringFlag(parsed, 'output')
        const storeRef = stringFlag(parsed, 'store')
        if (deps.exec === undefined) {
          throw new Error(
            "'ab artifact download' needs an exec seam — this is a wiring bug in the ab binary",
          )
        }
        // A stream-addressed first positional can never be a build slug: the
        // dispatcher's slug charset forbids ':'. Repo-scoped streams take the
        // one-positional operator form; everything else stays on the unchanged
        // build-scoped path.
        if (first?.startsWith('stream:')) {
          const streamUsage =
            'usage: ab artifact download stream:<id>[@rev] --output <file> [--store <ref>] (§8.2)'
          if (second !== undefined || outputPath === undefined) throw new Error(streamUsage)
          const downloaded = await artifactDownloadStream({
            targetRepo: deps.workspacePath,
            env: deps.processEnv ?? {},
            exec: deps.exec,
            spec: first,
            outputPath,
            ...(storeRef !== undefined ? { storeRef } : {}),
            ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
          })
          stdout(
            `downloaded ${downloaded.artifact.meta.kind}@${downloaded.artifact.meta.revision} to ${downloaded.outputPath}`,
          )
          return 0
        }
        const [build, spec] = parsed.positionals
        if (
          build === undefined ||
          spec === undefined ||
          parsed.positionals.length !== 2 ||
          outputPath === undefined
        ) {
          throw new Error(usage)
        }
        const downloaded = await artifactDownload({
          targetRepo: deps.workspacePath,
          env: deps.processEnv ?? {},
          exec: deps.exec,
          build,
          spec,
          outputPath,
          ...(storeRef !== undefined ? { storeRef } : {}),
          ...(deps.openStore !== undefined ? { openStore: deps.openStore } : {}),
        })
        stdout(
          `downloaded ${downloaded.artifact.meta.kind}@${downloaded.artifact.meta.revision} to ${downloaded.outputPath}`,
        )
        return 0
      }

      const session = requireSession(command, deps)
      if (sub === 'put') {
        const usage = 'usage: ab artifact put <kind> <file> [--attach] (§8.2)'
        const parsed = parseArgs(more, { attach: 'boolean' }, usage)
        const [kind, file] = parsed.positionals
        if (kind === undefined || file === undefined || parsed.positionals.length !== 2) {
          throw new Error(usage)
        }
        const attach = parsed.flags.has('attach')
        const meta = await artifactPut(session, kind, file, { attach })

        // A designation made after the PR exists (verify after reconcile or a
        // finalize post-step) prepares hosted attachments. Every
        // external side effect is best-effort after the atomic designation.
        if (attach) {
          try {
            const events = (await readBuildFacts(session.store, session.env.build)).value
            const pr = events.state.pr
            if (pr !== undefined) {
              try {
                await preparePrAttachments(session, events, pr.url)
              } catch {
                // A post-upload hosted-fact failure records the exact public
                // asset identity before throwing. Keep going so its hosting
                // failure cannot suppress the complete text projection.
              }
            }
          } catch {
            // Reading the optional PR projection is best-effort too.
          }
        }

        // The assigned rev is the command's one output (§8.2).
        stdout(String(meta.revision))
        return 0
      }
      if (sub === 'get') {
        const usage = 'usage: ab artifact get <kind>[@rev] (§8.2)'
        const parsed = parseArgs(more, {}, usage)
        const [spec] = parsed.positionals
        if (spec === undefined || parsed.positionals.length !== 1) {
          throw new Error(usage)
        }
        const artifact = await artifactGet(session, spec)
        stdout(textContent(artifact))
        return 0
      }
      throw new Error('usage: ab artifact <put|get|download> … (§8.2)')
    }

    case 'observe': {
      const { observe } = await import('./observe')
      const usage =
        'usage: ab observe --kind <followup|refactor|latent-bug> [--files a,b] [--refs x,y] <summary> (§8.2)'
      const parsed = parseArgs(rest, { kind: 'value', files: 'value', refs: 'value' }, usage)
      const kind = stringFlag(parsed, 'kind')
      if (kind === undefined) {
        throw new Error("'ab observe' requires --kind <followup|refactor|latent-bug> (§8.2)")
      }
      const session = requireSession(command, deps)
      const summary = parsed.positionals.join(' ')
      const files = listFlag(parsed, 'files')
      const refs = listFlag(parsed, 'refs')
      const event = await observe(session, {
        kind,
        summary,
        ...(files !== undefined ? { files } : {}),
        ...(refs !== undefined ? { refs } : {}),
      })
      stdout(`observation recorded: ${event.payload.id}`)
      return 0
    }

    case 'issue': {
      const { downgradeIssueLink } = await import('./issue-links')
      const usage = 'usage: ab issue downgrade <N> --reason <text>'
      const [sub, ...more] = rest
      if (sub !== 'downgrade') throw new Error(usage)
      const parsed = parseArgs(more, { reason: 'value' }, usage)
      const [issue] = parsed.positionals
      if (issue === undefined || parsed.positionals.length !== 1) throw new Error(usage)
      const reason = stringFlag(parsed, 'reason')
      if (reason === undefined) throw new Error("'ab issue downgrade' requires --reason <text>")
      const session = requireSession(command, deps)
      const event = await downgradeIssueLink(session, { issue, reason })
      stdout(`issue #${event.payload.issue} downgraded to refs (seq ${event.seq})`)
      return 0
    }

    case 'done': {
      const { done } = await import('./terminals')
      const session = requireSession(command, deps)
      const usage = 'usage: ab done [--notes <file>] [--no-improvement <reason>] (§8.2)'
      const parsed = parseArgs(rest, { notes: 'value', 'no-improvement': 'value' }, usage)
      if (parsed.positionals.length > 0) throw new Error(usage)
      const notes = stringFlag(parsed, 'notes')
      const noImprovement = stringFlag(parsed, 'no-improvement')
      const event = await done(session, {
        ...(notes !== undefined ? { notes } : {}),
        ...(noImprovement !== undefined ? { noImprovement } : {}),
      })
      stdout(
        event.type === 'implement.declined'
          ? `${event.type} recorded (seq ${event.seq}); the attempt ends without review or merge — this session is complete`
          : event.type === 'publication.requested'
            ? `${event.type} recorded (seq ${event.seq}); publication is pending — do not run ab done again`
            : event.type === 'escalation.raised'
              ? `implement produced no commits over its base — escalation ${(event.payload as { id: string }).id} recorded (seq ${event.seq}); this session is complete, do not run another terminal`
              : `${event.type} recorded (seq ${event.seq})`,
      )
      return 0
    }

    case 'propose': {
      const { propose } = await import('./terminals')
      const session = requireSession(command, deps)
      const usage = 'usage: ab propose <file> | ab propose --none <reason> (§8.2)'
      const parsed = parseArgs(rest, { none: 'value' }, usage)
      const none = stringFlag(parsed, 'none')
      if (
        parsed.positionals.length > 1 ||
        (parsed.positionals.length === 1) === (none !== undefined)
      )
        throw new Error(usage)
      const event = await propose(
        session,
        none !== undefined ? { none } : { file: parsed.positionals[0]! },
      )
      stdout(`${event.type} recorded (seq ${event.seq})`)
      return 0
    }

    case 'verdict': {
      const { verdict } = await import('./terminals')
      const usage =
        'usage: ab verdict <approve|revise|escalate|pass|fail|skip> ' +
        '[--findings <json>] [--notes <file>] [--reason <text>] [--report <file>] (§8.2)'
      const parsed = parseArgs(
        rest,
        {
          findings: 'value',
          notes: 'value',
          reason: 'value',
          report: 'value',
        },
        usage,
      )
      const [kind] = parsed.positionals
      if (kind === undefined || parsed.positionals.length !== 1) {
        throw new Error(usage)
      }
      const session = requireSession(command, deps)
      const notes = stringFlag(parsed, 'notes')
      const findings = stringFlag(parsed, 'findings')
      const reason = stringFlag(parsed, 'reason')
      const report = stringFlag(parsed, 'report')
      const events = await verdict(session, {
        verdict: kind,
        ...(notes !== undefined ? { notes } : {}),
        ...(findings !== undefined ? { findings } : {}),
        ...(reason !== undefined ? { reason } : {}),
        ...(report !== undefined ? { report } : {}),
      })
      for (const event of events) stdout(`${event.type} recorded (seq ${event.seq})`)
      return 0
    }

    case 'escalate': {
      const { escalate } = await import('./terminals')
      const usage = 'usage: ab escalate <question> [--refs a,b] (§8.2)'
      const parsed = parseArgs(rest, { refs: 'value' }, usage)
      const question = parsed.positionals.join(' ')
      if (question === '') {
        throw new Error('usage: ab escalate <question> [--refs a,b] (§8.2)')
      }
      const session = requireSession(command, deps)
      const refs = listFlag(parsed, 'refs')
      const event = await escalate(session, {
        question,
        ...(refs !== undefined ? { refs } : {}),
      })
      stdout(`escalation raised: ${event.payload.id}`)
      return 0
    }

    case 'wait-on': {
      const { waitOn } = await import('./terminals')
      const usage = 'usage: ab wait-on <ticket-id>... --reason <text>'
      const parsed = parseArgs(rest, { reason: 'value' }, usage)
      if (parsed.positionals.length === 0) throw new Error(usage)
      const reason = stringFlag(parsed, 'reason')
      if (reason === undefined) throw new Error("'ab wait-on' requires --reason <text>")
      const session = requireSession(command, deps)
      const event = await waitOn(session, { tickets: parsed.positionals, reason })
      stdout(
        `wait requested on ${event.payload.tickets.join(', ')} (${event.payload.id}); ` +
          'this session is complete. The dispatcher checks the tickets: if it accepts, the ' +
          'build waits without a slot; if it refuses, this phase re-runs with the reason in ' +
          'its guidance.',
      )
      return 0
    }

    default: {
      stderr(`unknown command "${command}"\n\n${renderTopLevelHelp()}`)
      return 1
    }
  }
}
