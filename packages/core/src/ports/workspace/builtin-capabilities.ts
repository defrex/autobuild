/**
 * The full capability objects for the builtin workspace providers (AUT-516).
 * The parse-time subset lives in `config/schema.ts`'s
 * `BUILTIN_WORKSPACE_PROVIDER_CONFIG` because config validation must be
 * statically reachable without the registry; this module assembles the FULL
 * declarations — including the registry-seam behaviors — and is attached to
 * the builtin registrations by `plugins/registry.ts`.
 *
 * Import graph discipline: this module imports `config/schema.ts`,
 * `git-worktree.ts`, and the shared vercel capability module; nothing
 * imports it from `schema.ts`, so no cycle exists. `vercel-sandbox.ts` is
 * loaded lazily by its factory, so the sandbox SDK stays out of every CLI
 * startup. The
 * `vercel-sandbox` entry's capabilities are the shared
 * `VERCEL_SANDBOX_CAPABILITIES` object (AUT-517) — the plugin package
 * references the same object, so the declarations cannot drift. The
 * construction-site `configRefusal` for git-worktree is set EXPLICITLY here,
 * not copied from the table's parse-site `configRefusalMessage` — the two
 * strings differ by design (the parse-site message adds the remediation
 * clause; the construction-site one does not).
 *
 * This `BUILTINS` record is the single source of truth for which builtins
 * exist: `plugins/registry.ts` derives its builtin workspace-provider set
 * from `builtinWorkspaceProviderNames()` (AUT-579), so adding an entry here
 * (plus the config-table half that AUT-573's parity tests pin) completes
 * the registration step — no registry edit is required.
 */
import { join, resolve } from 'node:path'
import type { VercelSandboxConfig, WorkspaceConfig } from '../../config/schema'
import type { WorkspaceProviderCapabilities } from './provider-capabilities'
import type { CreateWorkspaceProviderOptions } from './create'
import { GitWorktreeProvider } from './git-worktree'
import { VERCEL_SANDBOX_CAPABILITIES } from './vercel-capabilities'
import type { WorkspaceProvider } from '../types'

/** The git-worktree construction-site refusal: no remediation clause, unlike
 * the parse-site message in the config table. */
const GIT_WORKTREE_CONSTRUCTION_REFUSAL =
  '[workspace.config] is not supported by the builtin "git-worktree" provider'

interface BuiltinWorkspaceProviderDeclaration {
  capabilities: WorkspaceProviderCapabilities
  builtinFactory: (
    config: WorkspaceConfig,
    opts: CreateWorkspaceProviderOptions,
    parsed: unknown,
  ) => WorkspaceProvider | Promise<WorkspaceProvider>
}

const BUILTINS: Record<string, BuiltinWorkspaceProviderDeclaration> = {
  'git-worktree': {
    capabilities: {
      configRefusal: GIT_WORKTREE_CONSTRUCTION_REFUSAL,
    },
    builtinFactory(_config, opts) {
      // Its provider config is always `{}`: the refusal (parse site and
      // construction site alike) has already rejected anything else.
      return new GitWorktreeProvider({
        root: resolve(opts.worktreeRoot),
        ...(opts.isolatedWorktreeRoot !== undefined
          ? { isolatedRoot: opts.isolatedWorktreeRoot }
          : {}),
        sandboxRoot:
          opts.sandboxRoot ?? resolve(join(opts.worktreeRoot, '..', 'orchestrator-sandboxes')),
        setupCommand: opts.sandboxSetupCommand,
        sandboxEnvironmentVariables: opts.sandboxEnvironmentVariables,
        envSource: opts.env,
      })
    },
  },
  'vercel-sandbox': {
    capabilities: VERCEL_SANDBOX_CAPABILITIES,
    async builtinFactory(_config, opts, parsed) {
      const { VercelSandboxProvider } = await import('./vercel-sandbox')
      // storeRef/storeToken are guaranteed present: the pre-split
      // storeRequirements check in createWorkspaceProvider ran before
      // construction.
      return new VercelSandboxProvider({
        config: parsed as VercelSandboxConfig,
        env: opts.env,
        storeRef: opts.storeRef!,
        storeToken: opts.storeToken!,
        repo: resolve(opts.repoRoot),
        runtimeReferences: opts.runtimeReferences ?? [],
        accounts: opts.accounts,
        setupCommand: opts.sandboxSetupCommand,
        sandboxEnvironmentVariables: opts.sandboxEnvironmentVariables,
        ...(opts.sandboxIdleMinutes !== undefined
          ? { sandboxIdleMinutes: opts.sandboxIdleMinutes }
          : {}),
        ...(opts.origin !== undefined ? { origin: opts.origin } : {}),
        ...(opts.remoteBranchHead !== undefined ? { remoteBranchHead: opts.remoteBranchHead } : {}),
        ...(opts.refusedArchive !== undefined ? { refusedArchive: opts.refusedArchive } : {}),
        ...(opts.sandboxEgressReadCredential !== undefined
          ? { egressReadCredential: opts.sandboxEgressReadCredential }
          : {}),
        ...(opts.fetchFn !== undefined ? { fetch: opts.fetchFn } : {}),
        ...(opts.invocationDeadlineAt !== undefined
          ? { invocationDeadlineAt: opts.invocationDeadlineAt }
          : {}),
      })
    },
  },
}

/** Every builtin provider name, for parity checks over the declaration
 * tables (AUT-573): the parse-time table in `config/schema.ts` and the FULL
 * declarations here must cover the same provider set. */
export function builtinWorkspaceProviderNames(): readonly string[] {
  return Object.keys(BUILTINS)
}

/** The FULL capability object of a builtin workspace provider, `undefined`
 * for any other name. Used by pre-registry seams (guest probe, init
 * preflight) that cannot consult the plugin registry. */
export function builtinWorkspaceProviderCapabilities(
  name: string,
): WorkspaceProviderCapabilities | undefined {
  return BUILTINS[name]?.capabilities
}

/** The builtin registration extras for `plugins/registry.ts`: the capability
 * object plus the host-owned construction closure. */
export function builtinWorkspaceProviderRegistration(
  name: string,
): BuiltinWorkspaceProviderDeclaration | undefined {
  const builtin = BUILTINS[name]
  return builtin === undefined
    ? undefined
    : { capabilities: builtin.capabilities, builtinFactory: builtin.builtinFactory }
}
