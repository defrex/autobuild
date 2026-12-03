import { z } from 'zod'
import type { ForgeRateLimitObservation } from './forge-telemetry'
/** Additive plugin API: recognizable across separately loaded SDK copies. */
export type ForgeFailureDetails =
  | {
      kind: 'rate-limited'
      resetAt: string
      /** Set when the limited request carried no credential: why it went out
       * anonymously. Such a limit belongs to the caller's network address, not
       * to the dispatcher's credential, so it never pauses the repository. */
      unauthenticated?: string
    }
  | { kind: 'transient'; retry: 'retryable' }

export class ForgeFailure extends Error {
  readonly forgeFailure = 'autobuild.forge-failure.v1' as const
  constructor(
    message: string,
    readonly details: ForgeFailureDetails,
  ) {
    super(message)
    this.name = 'ForgeFailure'
    if (!isForgeFailure(this)) throw new TypeError('Invalid forge failure details')
  }
}

export function isForgeFailure(error: unknown): error is ForgeFailure {
  if (!error || typeof error !== 'object') return false
  const value = error as ForgeFailure
  if (
    value.forgeFailure !== 'autobuild.forge-failure.v1' ||
    typeof value.message !== 'string' ||
    value.message.length === 0
  )
    return false
  const details = value.details
  return (
    !!details &&
    ((details.kind === 'rate-limited' &&
      z.iso.datetime().safeParse(details.resetAt).success &&
      (details.unauthenticated === undefined ||
        (typeof details.unauthenticated === 'string' && details.unauthenticated.length > 0))) ||
      (details.kind === 'transient' && details.retry === 'retryable'))
  )
}

/** A GitHub API request refused before sending because the process has no
 * credential where one is required (a remote guest, or a hosted backend). It
 * is deliberately not a `ForgeFailure`: it is neither a rate limit nor
 * transient, and retrying cannot succeed without a credential. */
export class ForgeCredentialMissing extends Error {
  readonly credential = 'GITHUB_TOKEN or GH_TOKEN' as const
  constructor(
    readonly process: string,
    readonly reason: string,
  ) {
    super(
      `${process}: GitHub API request refused — no GitHub credential (${reason}). ` +
        'Provide GITHUB_TOKEN or GH_TOKEN to this process; remote guests receive no forge ' +
        'credential, so their GitHub API work must run kernel-side.',
    )
    this.name = 'ForgeCredentialMissing'
  }
}

/** An immutable `refs/autobuild/archive/` ref already names a different
 * commit. This is an integrity failure: it is never retried and never falls
 * back to another retention store. */
export class ArchiveConflictError extends Error {
  readonly archiveConflict = 'autobuild.archive-conflict.v1' as const
  constructor(message: string, options?: { cause?: unknown }) {
    super(message, options)
    this.name = 'ArchiveConflictError'
  }
}

export function isArchiveConflict(error: unknown): error is ArchiveConflictError {
  return (
    !!error &&
    typeof error === 'object' &&
    (error as ArchiveConflictError).archiveConflict === 'autobuild.archive-conflict.v1'
  )
}

/** A forge cannot list one directory of a commit's tree completely (GitHub:
 * a single directory with more than 100,000 direct entries). `readTree`
 * throws this rather than ever returning a partial listing. */
export class ForgeTreeUnlistable extends Error {
  readonly treeUnlistable = 'autobuild.tree-unlistable.v1' as const
  readonly directory: string
  constructor(directory: string) {
    super(`forge cannot list directory ${directory === '' ? '/' : directory} completely`)
    this.name = 'ForgeTreeUnlistable'
    this.directory = directory
  }
}

/** Brand check, so an adapter built against another copy of the plugin SDK is
 * still recognized. */
export function isForgeTreeUnlistable(error: unknown): error is ForgeTreeUnlistable {
  return (
    !!error &&
    typeof error === 'object' &&
    (error as ForgeTreeUnlistable).treeUnlistable === 'autobuild.tree-unlistable.v1' &&
    typeof (error as ForgeTreeUnlistable).directory === 'string'
  )
}

export interface ForgeRejectionDetails {
  /** Human-readable forge name, e.g. `GitHub`. */
  forge: string
  /** The forge's 4xx HTTP status. */
  status: number
  /** The forge's own answer, verbatim. */
  forgeMessage: string
}

/** A non-transient, non-rate-limit client-error answer from the forge. Unlike a
 * `ForgeFailure`, retrying the same request cannot succeed without a change. */
export class ForgeRejection extends Error {
  readonly forgeRejection = 'autobuild.forge-rejection.v1' as const
  readonly forge: string
  readonly status: number
  readonly forgeMessage: string
  constructor(message: string, details: ForgeRejectionDetails) {
    super(message)
    this.name = 'ForgeRejection'
    this.forge = details.forge
    this.status = details.status
    this.forgeMessage = details.forgeMessage
    if (!isForgeRejection(this)) throw new TypeError('Invalid forge rejection details')
  }
}

export function isForgeRejection(error: unknown): error is ForgeRejection {
  if (!error || typeof error !== 'object') return false
  const value = error as ForgeRejection
  return (
    value.forgeRejection === 'autobuild.forge-rejection.v1' &&
    typeof value.message === 'string' &&
    value.message.length > 0 &&
    typeof value.forge === 'string' &&
    value.forge.length > 0 &&
    Number.isInteger(value.status) &&
    value.status >= 400 &&
    value.status <= 499 &&
    typeof value.forgeMessage === 'string' &&
    value.forgeMessage.length > 0
  )
}

export interface ForgeRequestContext {
  outcome?: 'restPrimary' | 'restNotModified' | 'graphql'
  build?: string
  /** Latest primary-limit headers observed on this response; adapters omit when absent. */
  rateLimit?: ForgeRateLimitObservation
}
/** Called once for each actual provider request, including failed requests. */
export type ForgeRequestObserver = (context: ForgeRequestContext) => void

/** Git's network diagnostics have no structured HTTP response. Keep this
 * deliberately narrow: policy refusals and local validation never qualify. */
export function classifyGitNetworkFailure(error: unknown): unknown {
  if (isForgeFailure(error)) return error
  const message = error instanceof Error ? error.message : String(error)
  if (
    /\b(?:401|403|429)\b|authentication failed|permission denied|\[rejected\]|stale info|non-fast-forward/i.test(
      message,
    )
  )
    return error
  const code = error && typeof error === 'object' && 'code' in error ? error.code : undefined
  if (
    ['ECONNRESET', 'ETIMEDOUT', 'ESOCKETTIMEDOUT', 'UND_ERR_CONNECT_TIMEOUT'].includes(
      String(code),
    ) ||
    /\b(?:HTTP(?:\/\S+)?\s+|returned error:\s*|HTTP code[ =]+)5\d\d\b|\bService Unavailable\b|connection reset|ECONNRESET|ETIMEDOUT|connection timed out|operation timed out|request timed out/i.test(
      message,
    )
  )
    return new ForgeFailure(message, { kind: 'transient', retry: 'retryable' })
  return error
}

/** The forge refused a webhook read or write: the credential may not manage
 * repository webhooks. `detail` says which permission would. */
export class ForgeWebhookDenied extends Error {
  readonly webhookDenied = 'autobuild.webhook-denied.v1' as const
  readonly detail: string
  constructor(detail: string) {
    super(`forge refused webhook management: ${detail}`)
    this.name = 'ForgeWebhookDenied'
    this.detail = detail
  }
}

/** Brand check, so an adapter built against another copy of the plugin SDK is
 * still recognized. */
export function isForgeWebhookDenied(error: unknown): error is ForgeWebhookDenied {
  return (
    !!error &&
    typeof error === 'object' &&
    (error as ForgeWebhookDenied).webhookDenied === 'autobuild.webhook-denied.v1' &&
    typeof (error as ForgeWebhookDenied).detail === 'string'
  )
}

/** `ensureWebhook` needed to write a hook but was given no signing key. Every
 * hook write sets a known key, so the caller fetches or rotates one first. */
export class ForgeWebhookSecretRequired extends Error {
  readonly webhookSecretRequired = 'autobuild.webhook-secret-required.v1' as const
  constructor(url: string) {
    super(`writing the webhook for ${url} requires a signing key`)
    this.name = 'ForgeWebhookSecretRequired'
  }
}

export function isForgeWebhookSecretRequired(error: unknown): error is ForgeWebhookSecretRequired {
  return (
    !!error &&
    typeof error === 'object' &&
    (error as ForgeWebhookSecretRequired).webhookSecretRequired ===
      'autobuild.webhook-secret-required.v1'
  )
}
