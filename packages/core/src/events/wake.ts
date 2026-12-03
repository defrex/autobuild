/**
 * The wake classification (RFC 0008 §5.1, SPEC §7.2): which writes mean a
 * build or repository needs the dispatcher's attention.
 *
 * A **wake** build event moves the build's wake position, and with it the
 * repository's wake head. A **quiet** build event is visit bookkeeping that
 * needs no follow-up: it still moves the change position, but never the wake
 * position. Every `EventType` is classified here, so adding a type without
 * classifying it fails type checking. A build type the store does not
 * recognize (a newer writer's) counts as wake.
 *
 * Repository events are mostly per-pass bookkeeping, so the default is the
 * other way round: only the types listed as wake move the wake head, and an
 * unrecognized repository type is quiet.
 *
 * The store triggers are generated from these tables, so the SQL adapters can
 * never drift from them.
 */
import type { EventType } from './payloads'
import type { RepositoryEventType } from './repository'

export type WakeClass = 'wake' | 'quiet'

const W = 'wake' as const
const Q = 'quiet' as const

export const buildEventWake = {
  'build.compatibility-deferred': W,
  'build.created': W,
  'node.opening': W,
  'node.restack-requested': W,
  'node.restack-satisfied': W,
  'node.restack-availability-observed': W,
  'node.parent-distance': W,
  'node.parent-requested': W,
  'node.parent-accepted': W,
  'node.parent-pr-retargeted': W,
  'node.parent-completed': W,
  'node.parent-cancelled': W,
  'node.parent-rejection-cleared': W,
  'node.parent-rejected': W,
  'node.opened': W,
  'optimization.objective-accepted': W,
  'optimization.objective-revised': W,
  'optimization.baseline-measured': W,
  'optimization.noise-exceeded': W,
  'optimization.proposal-requested': W,
  'optimization.proposal-deferred': W,
  'optimization.proposal-withdrawn': W,
  'optimization.attempts-proposed': W,
  'attempt.measurement-requested': W,
  'attempt.sampled': W,
  'attempt.measured': W,
  'optimization.progress-measured': W,
  'attempt.settled': W,
  'attempt.merged-unmeasured': W,
  'optimization.stopped': W,
  'optimization.activity-recorded': W,
  'attempt.ticket-rejected': W,
  'attempt.branch-deleted': W,
  'attempt.branch-cleanup-failed': W,
  'panel.started': W,
  'panel.judge-started': W,
  'panel.preferred': W,
  'panel.judged': W,
  'panel.judge-ended': W,
  'node.writer-reserved': W,
  'node.item-prepared': W,
  'node.item-replayed': W,
  'node.item-conflicted': W,
  'node.item-regenerated': W,
  'node.publish-intended': W,
  'node.rewritten': W,
  'node.writer-settled': W,
  'node.contribution-recorded': W,
  'node.issue-links-recorded': W,
  'node.issue-links-published': W,
  'node.inventory': W,
  'integration.abandoned': W,
  'integration.observed': W,
  'integration.verification-failed': W,
  'integration.prepared': W,
  'integration.landing-intended': W,
  'integration.landed': W,
  'integration.audited': W,
  // A visit's own checkpoint: the node is idle until its due time.
  'node.poll-checked': Q,
  'node.compared': W,
  'pr.opened': W,
  'build.completed': W,
  'runner.runtime-recorded': W,
  'runner.attached': W,
  'runner.setup-failed': W,
  'workspace.provisioned': W,
  'workspace.cleanup-required': W,
  'workspace.fenced': W,
  'workspace.commits-preserved': W,
  'workspace.commits-retained': W,
  'workspace.commits-lost': W,
  'workspace.released': W,
  'workspace.provision-started': W,
  'execution.relaunch-requested': W,
  'execution.drain-authorized': W,
  'execution.drain-settled': W,
  'execution.started': W,
  'execution.ended': W,
  'execution.accounted': W,
  'infrastructure.failed': W,
  'infrastructure.cleanup-attempted': W,
  'pr-summary.requested': W,
  'pr-summary.attempted': W,
  'pr-summary.result': W,
  'pr-summary.settled': W,
  'finalize.step-started': W,
  'publication.retry-scheduled': W,
  'publication.retry-exhausted': W,
  'publication.requested': W,
  'publication.candidate-retired': W,
  'history.retained': W,
  'node.history-retained': W,
  'publication.lost': W,
  'abort.remote-branch-deleted': W,
  'abort.local-branch-deleted': W,
  'abort.ticket-returned': W,
  'build.ticket-returned': W,
  'dispatch.failed': W,
  'dispatch.comment-posted': W,
  'build.pause-requested': W,
  'build.resume-requested': W,
  'build.abort-requested': W,
  'build.discard-requested': W,
  // Janitor episode and attempt records: the failure's `nextAttemptAt` is a
  // due time, not a wake.
  'build.janitor-attempt-failed': Q,
  'build.janitor-failing': Q,
  'build.janitor-escalated': Q,
  'build.janitor-recovered': Q,
  'landing.application-failed': W,
  'landing.decided': W,
  'landing.deferred': W,
  'landing.consent-revoked': W,
  'build.hold-requested': W,
  'build.priority-set': W,
  'build.land-requested': W,
  'build.reopened': W,
  'landing.command-acknowledged': W,
  'landing.native-enable-started': W,
  'landing.polling-selected': W,
  'landing.human-merge-required': W,
  'landing.forge-merged': W,
  'landing.native-applied': W,
  'build.auto-merge-requested': W,
  'build.auto-merge-cancelled': W,
  'build.auto-merge-default-observed': W,
  'build.paused': W,
  'build.resumed': W,
  'build.aborted': W,
  'spec.imported': W,
  'spec.authored': W,
  'spec.revised': W,
  'session.started': W,
  'session.suspended': W,
  'session.resumed': W,
  'session.resume-fallback': W,
  'session.native-handle-recorded': W,
  'session.ended': W,
  'plan.started': W,
  'plan.completed': W,
  'plan-review.started': W,
  'plan-review.verdict': W,
  'implement.started': W,
  'implement.completed': W,
  'implement.declined': W,
  'code-review.started': W,
  'code-review.verdict': W,
  'verify.config-captured': W,
  'verify.config-superseded': W,
  'verify.started': W,
  'verify.reconcile-policy-captured': W,
  'verify.completed': W,
  'verify.cancelled': W,
  'verify.stage-failed': W,
  'finalize.started': W,
  'finalize.completed': W,
  'finalize.step-completed': W,
  'pr-attachment.designated': W,
  'pr-attachment.hosted': W,
  'pr-attachment.reclaimed': W,
  'pr-attachment.reclaim-failed': W,
  'pr.auto-merge-enabled': W,
  'pr.auto-merge-disabled': W,
  'pr.merged': W,
  'pr.closed': W,
  'pr.conflicted': W,
  'pr.checks-failed': W,
  'pr.checks-cleared': W,
  'reconcile.progress-checked': W,
  // A visit's measurement of the target's distance: bookkeeping.
  'target.distance': Q,
  // A verified webhook delivery: exactly the change that should wake the build.
  'forge.signaled': W,
  'pipeline.settled': W,
  'slot.admitted': W,
  'target.rewritten': W,
  'target.rewrite-cleared': W,
  'target.moved': W,
  'target.rewrite-reprovision-prepared': W,
  'target.rewrite-recovered': W,
  'restack.prepared': W,
  'restack.replayed': W,
  'restack.regenerated': W,
  'restack.publish-intended': W,
  'restack.rewritten': W,
  'restack.contended': W,
  'restack.completed': W,
  'restack.advanced': W,
  'reconcile.started': W,
  'reconcile.prepared': W,
  'reconcile.contended': W,
  'reconcile.replayed': W,
  'reconcile.publish-intended': W,
  'reconcile.rewritten': W,
  'reconcile.superseded': W,
  'propose.started': W,
  'propose.completed': W,
  'reconcile.completed': W,
  'head.paths-recorded': W,
  'issue-link.downgraded': W,
  'issue-links.sealed': W,
  // Observations are harvest input, never dispatcher work.
  'observation.recorded': Q,
  'escalation.raised': W,
  'escalation.answered': W,
  'session.build-read-failed': W,
  'session.build-read-recovered': W,
  'phase.deferred': W,
  'phase.deferral-escalated': W,
  'wait.requested': W,
  'wait.published': W,
  'wait.refused': W,
  'wait.entered': W,
  'wait.ended': W,
  'phase.failed': W,
} as const satisfies Record<EventType, WakeClass>

/**
 * Repository types. Wake: pause and resume and the operator settings every
 * pass samples, a configuration reload, a dispatcher runtime change from an
 * upgrade (not `dispatcher.runtime-recorded` or `dispatcher.run-started`,
 * which every run writes), and the clearing of a held repository condition.
 * Everything else is per-pass bookkeeping or an engagement that holds work.
 */
export const repositoryEventWake = {
  'dispatcher.placement-set': Q,
  'ticket-preparation.intended': Q,
  'ticket-preparation.claimed': Q,
  'ticket-preparation.creation-selected': Q,
  'ticket-preparation.failed': Q,
  'ticket-preparation.recovery-failed': Q,
  'ticket-preparation.handback-selected': Q,
  'ticket-preparation.resolved': Q,
  'ticket.handed-back': Q,
  'ticket.handback-settled': Q,
  'ticket.start-requested': Q,
  'ticket.start-cancelled': Q,
  'ticket.start-settled': Q,
  'ticket.identity-recorded': Q,
  'tickets.migration-recorded': Q,
  'dispatcher.forge-degraded': Q,
  'dispatcher.forge-recovered': W,
  'forge.credential-limited': Q,
  // Delivery bookkeeping; the signals it caused wake their builds.
  'forge.webhook-received': Q,
  // Degrading already makes the next pass poll every build; recovering only
  // widens the poll. Neither needs a full pass.
  'forge.webhook-unannounced': Q,
  'forge.webhook-degraded': Q,
  'forge.webhook-recovered': Q,
  'dispatcher.kernel-git-unavailable': Q,
  'dispatcher.kernel-git-recovered': W,
  'dispatcher.open-pr-backpressure-engaged': Q,
  'dispatcher.open-pr-backpressure-cleared': W,
  'hook.failing': Q,
  'hook.recovered': Q,
  'hook.skipped': Q,
  'change-presence.observed': Q,
  'dispatcher.ticket-source-dependency-limited': Q,
  'dispatcher.ticket-source-degraded': Q,
  'dispatcher.ticket-source-recovered': W,
  'harvest.pause-requested': Q,
  'harvest.resume-requested': Q,
  'harvest.paused': Q,
  'harvest.resumed': Q,
  'harvest.recovery-requested': Q,
  'harvest.recovery-exhausted': Q,
  'harvest.started': Q,
  'harvest.execution.authorized': Q,
  'harvest.execution.ended': Q,
  'harvest.execution.started': Q,
  'harvest.execution.released': Q,
  'harvest.step.started': Q,
  'harvest.step.completed': Q,
  'harvest.session.native-handle-recorded': Q,
  'harvest.session.suspended': Q,
  'harvest.session.resumed': Q,
  'harvest.session.resume-fallback': Q,
  'harvest.session.started': Q,
  'harvest.session.ended': Q,
  'harvest.proposals.submitted': Q,
  'harvest.review.verdict': Q,
  'harvest.proposal.id-reserved': Q,
  'harvest.proposal.filed': Q,
  'harvest.completed': Q,
  'harvest.escalated': Q,
  'harvest.failed': Q,
  'orchestrator.sandbox.provisioned': Q,
  'orchestrator.sandbox.resumed': Q,
  'orchestrator.sandbox.activity': Q,
  'orchestrator.sandbox.stopped': Q,
  'orchestrator.sandbox.released': Q,
  'orchestrator.sandbox.reset': Q,
  'orchestrator.sandbox.published': Q,
  'orchestrator.sandbox.provisioning': Q,
  'orchestrator.sandbox.provision-failed': Q,
  'orchestrator.sandbox.closed': Q,
  'orchestrator.sandbox.refreshed': Q,
  'orchestrator.sandbox.publish-failed': Q,
  'dispatcher.work-deferred': Q,
  'dispatcher.pass-cursors': Q,
  'dispatcher.pass-state': Q,
  'dispatcher.webhook-ping-reserved': Q,
  'dispatcher.ticket-scan-completed': Q,
  'dispatcher.upgrade-target-resolved': Q,
  'dispatcher.target-prepared': Q,
  'dispatcher.yield-requested': Q,
  'dispatcher.terminal-released': Q,
  'dispatcher.takeover': Q,
  'dispatcher.drain-settled': Q,
  'dispatcher.drain-deadline': Q,
  'account.credentials-unavailable': Q,
  'account.credentials-recovered': W,
  'dispatcher.upgrade-detected': Q,
  'dispatcher.upgrade-failed': Q,
  'dispatcher.runtime-rolled-back': W,
  'dispatcher.rollback-hold-cleared': W,
  'dispatcher.handoff-started': Q,
  'dispatcher.handoff-completed': W,
  'dispatcher.runtime-recorded': Q,
  'dispatcher.run-started': Q,
  'dispatcher.stop-requested': Q,
  'dispatcher.run-stopped': Q,
  'dispatcher.tick-yielded': Q,
  'dispatcher.forge-readiness-failed': Q,
  'dispatcher.config-rejected': Q,
  'dispatcher.config-publication-failed': Q,
  'dispatcher.tick-started': Q,
  'dispatcher.tick-completed': Q,
  'dispatcher.tick-failed': Q,
  'dispatcher.runner-settled': Q,
  'dispatcher.summary-handoff': Q,
  'dispatcher.harvest-runner-failed': Q,
  'dispatcher.upgrade-available': Q,
  'dispatcher.operator-reported': Q,
  'dispatcher.config-reloaded': W,
  'dispatcher.intake-set': W,
  'dispatcher.pause-set': W,
  'dispatcher.auto-merge-default-set': W,
} as const satisfies Record<RepositoryEventType, WakeClass>

export const QUIET_BUILD_EVENT_TYPES = (Object.keys(buildEventWake) as EventType[]).filter(
  (type) => buildEventWake[type] === Q,
)

export const WAKE_REPOSITORY_EVENT_TYPES = (
  Object.keys(repositoryEventWake) as RepositoryEventType[]
).filter((type) => repositoryEventWake[type] === W)

const REPOSITORY_WAKE = new Set<string>(WAKE_REPOSITORY_EVENT_TYPES)

const QUIET_BUILD = new Set<string>(QUIET_BUILD_EVENT_TYPES)

/** Whether a build event of `type` wakes its build. Unknown types wake. */
export function isWakeBuildEventType(type: string): boolean {
  return !QUIET_BUILD.has(type)
}

/** Whether a repository event of `type` wakes the repository. Unknown types
 * are quiet. */
export function isWakeRepositoryEventType(type: string): boolean {
  return REPOSITORY_WAKE.has(type)
}

/** A quoted, comma-joined SQL literal list of event types, for generated
 * trigger DDL. Types are asserted to be plain dotted kebab names first, so
 * quoting can never be escaped. */
export function sqlTextList(types: readonly string[]): string {
  return types
    .map((type) => {
      if (!/^[a-z0-9.-]+$/.test(type)) throw new Error(`unsafe event type in SQL list: ${type}`)
      return `'${type}'`
    })
    .join(', ')
}
