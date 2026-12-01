import type { DashboardBuild, DashboardHarvest, DashboardModel, EffectiveStatus } from './model'

export type DashboardBuildControl =
  | { key: 'p'; action: 'pause'; label: 'pause' }
  | { key: 'p'; action: 'cancel-pause'; label: 'cancel pause' }
  | { key: 'r'; action: 'resume'; label: 'resume' }

/** Authoritative effective-status mapping consumed by every dashboard frontend. */
export function dashboardBuildControl(status: EffectiveStatus): DashboardBuildControl | undefined {
  switch (status) {
    case 'running':
      return { key: 'p', action: 'pause', label: 'pause' }
    case 'pausing':
      return { key: 'p', action: 'cancel-pause', label: 'cancel pause' }
    case 'paused':
    case 'blocked':
    case 'waiting':
      return { key: 'r', action: 'resume', label: 'resume' }
    case 'collecting':
    case 'queued':
    case 'resuming':
    case 'aborting':
    case 'cleaning':
      return undefined
  }
}

export interface DashboardActionAvailability {
  primary?: DashboardBuildControl['action']
  abort: boolean
  discard: boolean
  autoMerge: boolean
  answer: boolean
}

export function buildActionAvailability(build: DashboardBuild): DashboardActionAvailability {
  // A completed build with an open escalation: acknowledging it is the only
  // action; the build never resumes, aborts or merges again.
  if (build.statusBasis?.done)
    return { abort: false, discard: false, autoMerge: false, answer: true }
  return {
    ...(dashboardBuildControl(build.status)
      ? { primary: dashboardBuildControl(build.status)!.action }
      : {}),
    abort: [
      'queued',
      'running',
      'collecting',
      'pausing',
      'paused',
      'resuming',
      'blocked',
      'waiting',
    ].includes(build.status),
    discard: build.kind !== 'integration' && build.status === 'queued',
    autoMerge: !['aborting', 'cleaning'].includes(build.status),
    // Answering an open ticket wait ends it early.
    answer: build.blockers.length > 0 || build.wait !== undefined,
  }
}

export function repositoryActionAvailability(model: DashboardModel) {
  return {
    intake: true,
    defaultAutoMerge: false,
    bulkPause: model.builds.some((build) => build.status === 'running'),
    bulkResume: model.builds.some((build) => build.status === 'paused'),
    harvestToggle: true,
    harvestRun: model.harvestPaused === false,
  }
}

export function harvestActionAvailability(harvest: DashboardHarvest | undefined) {
  return { resume: harvest?.action === 'resume', acknowledge: harvest?.action === 'acknowledge' }
}

/** Shared explanation for the two operator frontends. */
export const pauseResumeHelp =
  'Pause stops the live session immediately; resume continues where it stopped when supported. Remote or unsupported sessions rerun fresh.'
