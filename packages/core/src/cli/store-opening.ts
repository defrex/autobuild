import { untilDeadline } from './watch-lifetime'
/**
 * Production BuildStore composition for CLI commands.
 *
 * `repo-state.ts` owns repository identity and reference precedence, while
 * `store-ref.ts` remains the adapter-free local-vs-remote parser. This module
 * joins those seams to the production remote adapter and owns finite-command
 * store lifecycle.
 */
import {
  composeProductionStore,
  openStoreForRepoStateWith,
  type OpenedStoreContext,
  type OpenStoreForRepoStateOpts,
  type StoreOpener,
} from './production-store'
import type { Exec } from '../ports/workspace/git-worktree'
import { RemoteBuildStore } from '../store/remote/client'
import { scopeLocalStoreToPhaseSession } from '../store/phase-session'
import type { BuildStore } from '../store/types'
import {
  resolveAmbientReadSession,
  type AmbientReadSession,
  type CliEnv,
  type HarvestCliEnv,
} from './env'
import { resolveRepoState, type RepoStatePaths } from './repo-state'

export type { StoreOpener } from './production-store'

/** Production local/remote composition. The low-level parser stays injectable
 * and does not import the HTTP adapter. */
export const openProductionStore: StoreOpener = (ref, token) =>
  composeProductionStore(
    ref,
    token,
    (url, remoteToken) => new RemoteBuildStore({ url, token: remoteToken }),
  )

/** Production composition for a bounded invocation: every remote Store
 * request goes through `fetchFn` (normally `budgetedFetch()`), so it is
 * cancelled at the current invocation phase's deadline. */
export function budgetedProductionStore(fetchFn: typeof fetch): StoreOpener {
  return (ref, token) =>
    composeProductionStore(
      ref,
      token,
      (url, remoteToken) => new RemoteBuildStore({ url, token: remoteToken, fetchFn }),
    )
}

/** Apply validated ambient authority to a selected Store handle. Remote
 * handles retain server-side project authorization; every handle receives
 * the same in-process build/session scope. Keeping this primitive shared prevents
 * phase commands and ambient-aware query commands from drifting. */
function scopeSelectedStoreToPhaseSession(
  store: BuildStore,
  _ref: string,
  env: AmbientReadSession,
): BuildStore {
  return scopeLocalStoreToPhaseSession(
    store,
    'build' in env
      ? { kind: 'build', id: env.build, session: env.session }
      : { kind: 'repo', id: env.repo, session: env.session },
  )
}

/** Open the Store for a validated phase/Harvest ambient identity. */
export function openProductionSessionStore(env: CliEnv | HarvestCliEnv): BuildStore {
  return scopeSelectedStoreToPhaseSession(openProductionStore(env.store, env.token), env.store, env)
}

export type { OpenedStoreContext, OpenStoreForRepoStateOpts } from './production-store'

/** Open from an already canonicalized state selection. Dispatch uses this form
 * so repository topology and relative overrides are decided exactly once. */
export function openStoreForRepoState(
  state: RepoStatePaths,
  opts: OpenStoreForRepoStateOpts,
): OpenedStoreContext {
  return openStoreForRepoStateWith(state, opts, opts.openStore ?? openProductionStore)
}

export interface SessionlessStoreOpts extends OpenStoreForRepoStateOpts {
  /** Optional command-owned shutdown budget for handle closure. */
  closeDeadline?: AbortSignal
  targetRepo: string
  exec: Exec
  /** Explicit --store; precedence is applied by repo-state.ts. */
  storeRef?: string
}

/** Resolve the main checkout and sessionless reference precedence, then open
 * the selected production or injected store. The caller owns the handle. */
export async function openSessionlessStore(
  opts: SessionlessStoreOpts,
): Promise<OpenedStoreContext> {
  const state = await resolveRepoState({
    targetRepo: opts.targetRepo,
    exec: opts.exec,
    ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
    ...(opts.env.AB_STORE !== undefined ? { envStore: opts.env.AB_STORE } : {}),
  })
  return openStoreForRepoState(state, opts)
}

/** Finite command ownership boundary. Opening failures occur before the
 * try/finally, so only a successfully returned handle is ever closed.
 *
 * Ambient query openers apply in-process build/session scope to both local
 * and remote handles; the server additionally enforces project authority. */
export async function withSessionlessStore<T>(
  opts: SessionlessStoreOpts,
  use: (context: OpenedStoreContext) => Promise<T> | T,
): Promise<T> {
  const context = await openSessionlessStore(opts)
  try {
    return await use(context)
  } finally {
    await context.store.close()
  }
}

/** Dedicated opener for the finite query commands whose operator-sessionless
 * syntax is also useful inside a phase. Invalid ambient identity fails before
 * repository canonicalization or Store opening; absent identity preserves the
 * ordinary unscoped operator path. */
export async function openAmbientReadStore(
  opts: SessionlessStoreOpts,
): Promise<OpenedStoreContext> {
  const ambient = resolveAmbientReadSession(opts.env)
  const state = await resolveRepoState({
    targetRepo: opts.targetRepo,
    exec: opts.exec,
    ...(opts.storeRef !== undefined ? { storeRef: opts.storeRef } : {}),
    ...(opts.env.AB_STORE !== undefined ? { envStore: opts.env.AB_STORE } : {}),
  })
  const context = openStoreForRepoState(state, {
    ...opts,
    useProjectCredential: ambient === undefined,
  })
  if (ambient === undefined) return context
  return {
    ...context,
    ambient,
    store: scopeSelectedStoreToPhaseSession(context.store, state.storeRef, ambient),
  }
}

export async function withAmbientReadStore<T>(
  opts: SessionlessStoreOpts,
  use: (context: OpenedStoreContext) => Promise<T> | T,
): Promise<T> {
  const context = await openAmbientReadStore(opts)
  try {
    return await use(context)
  } finally {
    const closing = context.store.close()
    if (opts.closeDeadline) await untilDeadline(closing, opts.closeDeadline)
    else await closing
  }
}
