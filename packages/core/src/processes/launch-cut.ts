/**
 * A runner launch the bounded invocation's work deadline cut after the
 * build's execution lease was claimed (GitHub #1415). Kept free of runtime
 * imports so the dispatcher can recognise it without loading the
 * server-only invocation budget.
 */

export interface CutLaunch {
  slug: string
  /** The execution lease holder the cut launch claimed. */
  instance: string
  /** Whether the provider start was requested: only then can a guest be
   * running, and the lease is released only after a confirmed fence. */
  startRequested: boolean
  /** The open workspace the launch targeted, when known. */
  workspace?: { provider: string; ref: string }
}

/** Thrown by the CLI's launch when the work deadline cut it mid-flight with
 * its execution lease claimed and no execution handle. Nothing was recorded:
 * the dispatcher settles the lease in teardown and carries the launch in the
 * deferred-work hint. */
export class LaunchCutByDeadline extends Error {
  override readonly name = 'LaunchCutByDeadline'
  constructor(readonly cut: CutLaunch) {
    super(
      `the work deadline cut the launch of build ${cut.slug} ` +
        (cut.startRequested
          ? 'after its provider start was requested'
          : 'before its provider start'),
    )
  }
}

export function isLaunchCutByDeadline(error: unknown): error is LaunchCutByDeadline {
  return error instanceof LaunchCutByDeadline
}
