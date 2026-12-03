import { readinessChecks, type ForgeReadinessCheck } from './readiness'
import { hasBuildTrailer } from '../../kernel/build-identity'
import {
  landingMessage,
  neutralizeClosingReferences,
  withIssueKeywords,
} from '../../kernel/issue-keywords'
import { ForgeMergeQueueRejection, type BuildLandingOptions } from '../types'
import {
  ArchiveConflictError,
  ForgeRejection,
  ForgeTreeUnlistable,
  ForgeWebhookDenied,
  ForgeWebhookSecretRequired,
} from '../forge-failure'
import { findWebhookByUrl, webhookDrift } from '../../forge-signals/github'
import { createHash } from 'node:crypto'
import { gitBlobOid } from './git-blob'
import { findSummaryMarker } from './summary-marker'
/**
 * FakeForge (SPEC §3.2): in-memory Forge for seam tests. Gate existence and
 * current PR merge state are independent inputs, matching GitHubForge's safety
 * model; every native/direct mutation is journaled.
 */
import {
  classifyAutoMergeEnable,
  MERGE_CLEAR_STATES,
  type MergeGatePresence,
  type MergeStateStatus,
} from '../../kernel/auto-merge'
import type {
  AutoMergeDeferralReason,
  AutoMergeResult,
  ClosePrResult,
  PrAttachmentHosting,
  PrAttachmentReclaimRequest,
  PrAttachmentUploadRequest,
  Forge,
  ForgeTreeEntry,
  IssueLink,
  PrRef,
  PrState,
  HeadChecks,
} from '../types'
import type { HostedPrAttachmentAsset } from '../../ontology'

export interface PushRecord {
  workspacePath: string
  branch: string
}

export interface OpenPrRecord {
  workspacePath: string
  head: string
  base: string
  title: string
  body: string
  mergeMessage?: string
}

export interface CommentRecord {
  workspacePath: string
  number: number
  body: string
}

export interface GetPrStateRecord {
  workspacePath: string
  number: number
}

export interface AutoMergeRecord {
  workspacePath: string
  number: number
  enabled: boolean
  /** False on an idempotent retry or a result that leaves native state off. */
  changed: boolean
  /** The identity request an options-bearing enable or repair armed. */
  armed?: FakeArmedRequest
}

/** A native request's merge method and commit message, as GitHub stores it. */
export interface FakeArmedRequest {
  method: 'SQUASH' | 'MERGE' | 'REBASE'
  headline: string
  body: string
}

export interface SquashMergeRecord {
  buildSlug?: string
  workspacePath: string
  number: number
  expectedHeadSha: string
}

export interface ClosePrRecord {
  workspacePath: string
  number: number
}

export interface DeleteBranchRecord {
  workspacePath: string
  branch: string
}

export type PrAttachmentUploadRecord = PrAttachmentUploadRequest
export type PrAttachmentReclaimRecord = PrAttachmentReclaimRequest

/** Constant sha, or derived from the assigned PR number. */
export type HeadSha = string | ((number: number) => string)
export type MergeSha = string | ((number: number) => string)

type FakeGateState = MergeGatePresence | AutoMergeDeferralReason

/** A seeded tree file: content, a symlink target, or a submodule commit. */
export type FakeTreeFile = string | Uint8Array | { symlink: string } | { submodule: string }

/** Synthesize a commit's recursive tree listing from `files`: blob entries
 * with real git blob ids and sizes, plus directory entries whose ids are
 * deterministic over their children (a child change changes every ancestor). */
export function fakeTree(files: Record<string, FakeTreeFile>): {
  entries: ForgeTreeEntry[]
  blobs: Map<string, Uint8Array>
} {
  const encoder = new TextEncoder()
  const entries = new Map<string, ForgeTreeEntry>()
  const blobs = new Map<string, Uint8Array>()
  for (const [path, file] of Object.entries(files)) {
    if (typeof file === 'object' && 'submodule' in file) {
      entries.set(path, { path, mode: '160000', type: 'commit', oid: file.submodule })
      continue
    }
    const symlink = typeof file === 'object' && 'symlink' in file
    const bytes =
      typeof file === 'string'
        ? encoder.encode(file)
        : symlink
          ? encoder.encode(file.symlink)
          : (file as Uint8Array)
    const oid = gitBlobOid(bytes)
    blobs.set(oid, bytes)
    entries.set(path, {
      path,
      mode: symlink ? '120000' : '100644',
      type: 'blob',
      oid,
      size: bytes.byteLength,
    })
  }
  const dirs = new Set<string>()
  for (const path of entries.keys()) {
    const parts = path.split('/')
    for (let i = 1; i < parts.length; i++) dirs.add(parts.slice(0, i).join('/'))
  }
  // Deepest first, so each directory hashes its already-identified children.
  for (const dir of [...dirs].sort((a, b) => b.split('/').length - a.split('/').length)) {
    const children = [...entries.values()]
      .filter(
        (entry) =>
          entry.path.startsWith(`${dir}/`) && !entry.path.slice(dir.length + 1).includes('/'),
      )
      .map((entry) => `${entry.mode} ${entry.path} ${entry.oid}`)
      .sort()
    const oid = createHash('sha1')
      .update(`tree\0${children.join('\n')}`)
      .digest('hex')
    entries.set(dir, { path: dir, mode: '040000', type: 'tree', oid })
  }
  return { entries: [...entries.values()].sort((a, b) => (a.path < b.path ? -1 : 1)), blobs }
}

export class FakeForge implements Forge {
  readiness: ForgeReadinessCheck[] = readinessChecks(
    'pass',
    'Fake forge permits repository operations.',
  )
  async inspectReadiness() {
    return this.readiness
  }
  readonly linearStackMerges: { number: number; head: string }[] = []
  async inspectMergeFreshness(_branch: string) {
    return { fenced: false, evidence: ['Fake freshness enforcement is not configured'] }
  }
  async mergeLinearStack(_workspacePath: string, number: number, head: string): Promise<string> {
    this.assertPr(number)
    const pr = this.prs.get(number)!
    if (pr.state !== 'open' || pr.mergeable !== true || this.headShas.get(number) !== head)
      throw new Error('Fake stack merge requires an open mergeable exact head')
    const gate = this.gates.get(number) ?? this.defaultGatePresence
    if (gate !== 'absent') throw new Error('Fake stack merge is gated')
    const sha = this.resolveMergeSha(number)
    this.linearStackMerges.push({ number, head })
    this.prs.set(number, { state: 'merged', sha, headSha: head })
    return sha
  }
  readonly retargeted: { number: number; base: string }[] = []
  async retargetPr(workspacePath: string, number: number, base: string): Promise<void> {
    const pr = await this.inspectLandingPr(workspacePath, number)
    if (!pr.open) throw new Error(`PR #${number} is no longer open`)
    this.opened[number - 1]!.base = base
    this.retargeted.push({ number, base })
  }
  async inspectLandingPr(_workspacePath: string, number: number) {
    const pr = this.opened[number - 1]
    if (!pr) throw new Error(`FakeForge: missing PR refs #${number}`)
    return {
      base: pr.base,
      head: pr.head,
      headSha: this.headShas.get(number) ?? this.resolveHeadSha(number),
      open: this.prs.get(number)?.state === 'open',
    }
  }
  async inspectLandingGate(branch: string): Promise<import('../types').LandingGateInspection> {
    const index = this.opened.findIndex((pr) => pr.base === branch)
    const gate =
      index === -1
        ? this.defaultGatePresence
        : (this.gates.get(index + 1) ?? this.defaultGatePresence)
    if (typeof gate !== 'string') return { kind: 'unproven', reason: gate.detail }
    return gate === 'absent'
      ? { kind: 'proved-ungated' }
      : { kind: 'gated', reason: 'Fake destination requires merge gates' }
  }
  /** Seeded forge CI per exact head sha; an `Error` is thrown on read.
   * Unseeded heads report `unknown/unavailable`. */
  readonly headChecks = new Map<string, HeadChecks | Error>()
  /** Each `inspectHeadChecks` read, in order. */
  readonly headCheckReads: { workspacePath: string; sha: string }[] = []
  setHeadChecks(sha: string, checks: HeadChecks | Error): void {
    this.headChecks.set(sha, checks)
  }
  async inspectHeadChecks(workspacePath: string, sha: string): Promise<HeadChecks> {
    this.headCheckReads.push({ workspacePath, sha })
    const seeded = this.headChecks.get(sha)
    if (seeded instanceof Error) throw seeded
    return seeded ? structuredClone(seeded) : { kind: 'unknown', reason: 'unavailable' }
  }
  readonly name = 'fake'
  /** Absent by default, matching a forge without issue-closing support. */
  readonly closesIssues?: boolean
  /** Present only with `closesIssues`, like GitHub's PR body rewrite. */
  readonly updatePrIssueLinks?: Forge['updatePrIssueLinks']
  readonly issueLinkUpdates: { number: number; issueLinks: IssueLink[] }[] = []
  /** Each adoption by `openPr` that converged an open PR's keyword lines. */
  readonly issueLinkAdoptions: { number: number; issueLinks: IssueLink[] }[] = []
  /** Test knob: the next readbacks disagree with the composed body. */
  failIssueLinkReadback = false
  readonly archives = new Map<string, string>()
  /** Test knob: archive refs are refused, like a forge proxy that allows
   * branch pushes but no other refs. Nothing is recorded. */
  refuseArchives = false
  readonly rewrites: { branch: string; expected: string; sha: string }[] = []
  rewrite: import('../types').ForgeRewrite = {
    snapshot: async ({ branch }) => {
      const sha = this.remoteBranches.get(branch)
      if (sha === undefined) throw new Error(`fake: unknown build branch ${branch}`)
      return sha
    },
    archive: async ({ ref, sha }) => {
      const prior = this.archives.get(ref)
      if (prior !== undefined && prior !== sha)
        throw new ArchiveConflictError(`immutable archive ${ref} differs`)
      if (this.refuseArchives)
        throw new Error(`fake: archive publication rejected for ${ref} at ${sha}`)
      this.archives.set(ref, sha)
    },
    replace: async ({ branch, expected, sha }) => {
      const actual = this.remoteBranches.get(branch) ?? null
      if (actual === sha) return { kind: 'published' }
      if (actual !== expected) return { kind: 'lease-mismatch', actual }
      this.rewrites.push({ branch, expected, sha })
      this.remoteBranches.set(branch, sha)
      return { kind: 'published' }
    },
  }
  readonly prAttachments?: PrAttachmentHosting

  /** Optional checkout-less read seam (SPEC §16.1 pipeline pinning): seeded
   * remote branches (`branch` → sha) and file contents keyed `ref\0path`.
   * `remoteBranchSha` throws when the branch was never seeded — the same
   * not-found contract as the production adapters. */
  readonly remoteBranches = new Map<string, string>()
  readonly files = new Map<string, string>()
  readonly commitMessages = new Map<string, string>()
  readonly buildSlugs = new Map<number, string>()
  /** Seedable tree reads: listings by commit (unseeded commits list empty),
   * blob bytes by id, and commits whose listing throws `ForgeTreeUnlistable`
   * naming a directory. */
  readonly trees = new Map<string, ForgeTreeEntry[]>()
  readonly blobs = new Map<string, Uint8Array>()
  readonly unlistable = new Map<string, string>()
  readonly treeReads: string[] = []
  readonly blobReads: string[] = []

  /** Journals — public so tests assert directly on call order and args. */
  readonly pushes: PushRecord[] = []
  readonly opened: OpenPrRecord[] = []
  readonly comments: CommentRecord[] = []
  readonly getPrStateCalls: GetPrStateRecord[] = []
  readonly autoMergeCalls: AutoMergeRecord[] = []
  readonly squashMergeCalls: SquashMergeRecord[] = []
  readonly closePrCalls: ClosePrRecord[] = []
  readonly deleteBranchCalls: DeleteBranchRecord[] = []
  readonly prAttachmentUploads: PrAttachmentUploadRecord[] = []
  readonly prAttachmentReclaims: PrAttachmentReclaimRecord[] = []

  private nextNumber = 1
  private nextAttachmentAssetId = 1
  private headSha: HeadSha
  private mergeSha: MergeSha
  private readonly defaultGatePresence: MergeGatePresence
  private readonly prs = new Map<number, PrState>()
  private readonly headShas = new Map<number, string>()
  private readonly mergeStates = new Map<number, MergeStateStatus>()
  private readonly gates = new Map<number, FakeGateState>()
  private readonly autoMerge = new Map<number, boolean>()
  /** Modelled armed requests. An enabled PR without an entry is a legacy arm
   * (seeded or enabled without options) whose message is unmodelled and is
   * treated as matching. */
  private readonly armed = new Map<number, FakeArmedRequest>()
  /** Current PR title and body: the source of GitHub's fresh default message. */
  private readonly metadata = new Map<number, { title: string; body: string }>()
  /** PR number of every options-bearing readback of an enabled request. */
  readonly identityReads: number[] = []
  private readonly nativeDeferrals = new Map<number, AutoMergeDeferralReason>()
  private readonly squashErrors = new Map<number, string>()
  /** GraphQL availability, modelled like GitHubForge's per-instance memo:
   * one simulated probe while unknown, none once decided. */
  private graphqlUnavailable = false
  private graphqlDecided = false
  /** Simulated GraphQL requests: availability probes and native mutations. */
  graphqlRequests = 0
  /** Polls answered by the polling route's fast path alone. */
  pollingFastPath = 0
  /** Simulated merge-queue activity reads. */
  activityReads = 0
  private readonly mergeQueues = new Map<number, 'rule' | 'activity'>()
  private readonly mergeRefusals = new Map<number, string>()
  private readonly attachmentAssets = new Map<string, HostedPrAttachmentAsset>()
  private readonly attachmentUploadErrors: string[] = []
  private readonly attachmentReclaimErrors: string[] = []
  private readonly openPrRejections: { status: number; forgeMessage: string; forge: string }[] = []
  /** PR creates that reached the forge (adoptions of an open PR excluded). */
  openPrAttempts = 0
  private readonly closePrErrors: string[] = []
  private readonly deleteBranchErrors: string[] = []
  private readonly publishedBranches = new Set<string>()

  readonly nodeOpenings: { branch: string; sha: string }[] = []
  readonly nodeComparisons = new Map<string, number>()
  readonly nodeAncestors = new Map<string, Set<string>>()
  async createNodeBranch(branch: string, sha: string): Promise<string> {
    this.nodeOpenings.push({ branch, sha })
    const existing = this.remoteBranches.get(branch)
    if (existing !== undefined) {
      if (existing !== sha && !this.nodeAncestors.get(existing)?.has(sha))
        throw new Error(`node branch collision: ${branch}`)
      return existing
    }
    this.remoteBranches.set(branch, sha)
    return sha
  }
  async compareBranches(parent: string, head: string) {
    const parentSha = await this.remoteBranchSha(parent)
    const headSha = await this.remoteBranchSha(head)
    const ahead = this.nodeComparisons.get(`${parent}...${head}`)
    if (ahead === undefined && parentSha !== headSha)
      throw new Error('seed fake node comparison for differing heads')
    return { parentSha, headSha, ahead: ahead ?? 0 }
  }

  constructor(
    opts: {
      headSha?: HeadSha
      mergeSha?: MergeSha
      gatePresence?: MergeGatePresence
      /** Hosting is unsupported by default, matching a forge without this
       * optional capability. Tests opt in explicitly. */
      prAttachments?: boolean
      /** Compose issue keywords like GitHub; absent by default. */
      closesIssues?: boolean
    } = {},
  ) {
    if (opts.closesIssues === true) {
      this.closesIssues = true
      this.updatePrIssueLinks = async (_workspacePath, number, issueLinks) => {
        const pr = this.opened[number - 1]
        if (!pr || this.prs.get(number)?.state !== 'open')
          throw new Error(`PR #${number} is not open; issue keywords not updated`)
        this.issueLinkUpdates.push({ number, issueLinks: issueLinks.map((link) => ({ ...link })) })
        pr.title = neutralizeClosingReferences(pr.title, issueLinks)
        pr.body = withIssueKeywords(pr.body, issueLinks, { trailers: false })
        const metadata = this.metadata.get(number)
        if (metadata) metadata.body = pr.body
        if (this.failIssueLinkReadback)
          throw new Error(`PR #${number} body readback disagrees with issue keywords`)
      }
    }
    this.headSha = opts.headSha ?? ((n) => `sha-${n}`)
    this.mergeSha = opts.mergeSha ?? ((n) => `squash-${n}`)
    // Existing tests model the historical, gated native path unless they opt
    // into the ungated repository scenario explicitly.
    this.defaultGatePresence = opts.gatePresence ?? 'present'
    if (opts.prAttachments === true) {
      this.prAttachments = {
        upload: (request) => this.uploadPrAttachment(request),
        reclaim: (request) => this.reclaimPrAttachment(request),
      }
    }
  }

  private resolveHeadSha(number: number): string {
    return typeof this.headSha === 'string' ? this.headSha : this.headSha(number)
  }

  private resolveMergeSha(number: number): string {
    return typeof this.mergeSha === 'string' ? this.mergeSha : this.mergeSha(number)
  }

  private assertPr(number: number): void {
    if (!this.prs.has(number)) throw new Error(`FakeForge: unknown PR #${number}`)
  }

  private registerPr(number: number, state: PrState): void {
    this.prs.set(number, state)
    if (!this.headShas.has(number)) this.headShas.set(number, this.resolveHeadSha(number))
    if (!this.autoMerge.has(number)) this.autoMerge.set(number, false)
    if (!this.metadata.has(number))
      this.metadata.set(number, { title: `Fake PR #${number}`, body: '' })
    if (!this.gates.has(number)) this.gates.set(number, this.defaultGatePresence)
    if (!this.mergeStates.has(number)) {
      const mergeState: MergeStateStatus =
        state.state !== 'open'
          ? 'UNKNOWN'
          : state.mergeable === true
            ? 'CLEAN'
            : state.mergeable === false
              ? 'DIRTY'
              : 'UNKNOWN'
      this.mergeStates.set(number, mergeState)
    }
  }

  /** Overrides the headSha for PRs opened after this call. */
  setHeadSha(headSha: HeadSha): void {
    this.headSha = headSha
  }

  /** Drives lifecycle/mergeability independently from gate presence. */
  setPrState(number: number, state: PrState): void {
    const known = this.prs.has(number)
    this.registerPr(number, state)
    if (known && state.state === 'open') {
      this.mergeStates.set(
        number,
        state.mergeable === true ? 'CLEAN' : state.mergeable === false ? 'DIRTY' : 'UNKNOWN',
      )
    }
  }

  /** Seed the exact GitHub mergeStateStatus without changing mergeability. */
  setMergeStateStatus(number: number, state: MergeStateStatus): void {
    this.assertPr(number)
    this.mergeStates.set(number, state)
  }

  /** Seed gate existence independently from current merge status/check health. */
  setGatePresence(number: number, presence: MergeGatePresence): void {
    this.assertPr(number)
    this.gates.set(number, presence)
  }

  /** Seed a typed, fail-closed gate-probe/application deferral. */
  setAutoMergeDeferral(number: number, reason: AutoMergeDeferralReason): void {
    this.assertPr(number)
    this.gates.set(number, reason)
  }

  /** Compatibility convenience for generic gate-probe/auth/schema failures. */
  setGateProbeError(number: number, message: string): void {
    this.setAutoMergeDeferral(number, { code: 'unproven-gate-state', detail: message })
  }

  setRulesetsPlanLimitation(
    number: number,
    message = 'rulesets require a paid account plan',
  ): void {
    this.setAutoMergeDeferral(number, { code: 'github-plan-limitation', detail: message })
  }

  setRepositoryAutoMergeDisabled(
    number: number,
    message = 'GitHub reports allow_auto_merge=false',
  ): void {
    this.setAutoMergeDeferral(number, {
      code: 'repository-auto-merge-disabled',
      detail: message,
    })
  }

  /** Simulate a typed native auto-merge mutation/application failure. */
  setNativeAutoMergeError(number: number, message: string): void {
    this.assertPr(number)
    this.nativeDeferrals.set(number, { code: 'unproven-gate-state', detail: message })
  }

  clearNativeAutoMergeError(number: number): void {
    this.assertPr(number)
    this.nativeDeferrals.delete(number)
  }

  /** Model an environment whose GitHub GraphQL is refused (or restored).
   * Resets the availability memo, so the next full evaluation probes. */
  setGraphqlUnavailable(on = true): void {
    this.graphqlUnavailable = on
    this.graphqlDecided = false
  }

  private graphqlAvailable(): boolean {
    if (!this.graphqlDecided) {
      this.graphqlRequests += 1
      this.graphqlDecided = true
    }
    return !this.graphqlUnavailable
  }

  /** Seed a REST-visible merge queue on the PR's base: a ruleset rule or
   * recorded merge-queue activity. */
  setMergeQueue(number: number, evidence: 'rule' | 'activity'): void {
    this.assertPr(number)
    this.mergeQueues.set(number, evidence)
  }

  /** Make a `requireClearState` squash be refused at the merge request. */
  setMergeRefusal(number: number, message: string): void {
    this.assertPr(number)
    this.mergeRefusals.set(number, message)
  }

  private mergeClear(number: number): boolean {
    const state = this.prs.get(number)
    return (
      state?.state === 'open' &&
      state.mergeable === true &&
      MERGE_CLEAR_STATES.has(this.mergeStates.get(number) ?? 'UNKNOWN')
    )
  }

  private queueActivity(number: number): boolean {
    this.activityReads += 1
    return this.mergeQueues.get(number) === 'activity'
  }

  /** Simulate a guarded direct-squash command failure. */
  setSquashMergeError(number: number, message: string): void {
    this.assertPr(number)
    this.squashErrors.set(number, message)
  }

  /** Fail the next opt-in hosting call; queues permit deterministic mid-set failures. */
  failNextPrAttachmentUpload(message: string): void {
    this.attachmentUploadErrors.push(message)
  }

  /** Fail the next cleanup call; the following retry resumes normal behavior. */
  failNextPrAttachmentReclaim(message: string): void {
    this.attachmentReclaimErrors.push(message)
  }

  private attachmentAssetKey(request: PrAttachmentUploadRequest): string {
    return [
      request.target.repository,
      request.target.releaseId,
      request.prUrl,
      request.attachment.artifact.kind,
      request.attachment.artifact.rev,
      request.attachment.filename,
      request.attachment.mediaType,
      request.sha256,
    ].join('\0')
  }

  private async uploadPrAttachment(
    request: PrAttachmentUploadRequest,
  ): Promise<HostedPrAttachmentAsset> {
    this.prAttachmentUploads.push({
      ...request,
      content: request.content.slice(),
    })
    const error = this.attachmentUploadErrors.shift()
    if (error !== undefined) throw new Error(error)
    const key = this.attachmentAssetKey(request)
    const existing = this.attachmentAssets.get(key)
    if (existing !== undefined) return existing
    const assetId = this.nextAttachmentAssetId++
    const asset: HostedPrAttachmentAsset = {
      provider: 'github-release',
      repository: request.target.repository,
      releaseId: request.target.releaseId,
      assetId,
      url:
        `https://fake.forge/pr-attachments/${assetId}/` +
        encodeURIComponent(request.attachment.filename),
    }
    this.attachmentAssets.set(key, asset)
    return asset
  }

  private async reclaimPrAttachment(request: PrAttachmentReclaimRequest): Promise<void> {
    this.prAttachmentReclaims.push({ ...request, asset: { ...request.asset } })
    const error = this.attachmentReclaimErrors.shift()
    if (error !== undefined) throw new Error(error)
    for (const [key, asset] of this.attachmentAssets) {
      if (asset.assetId === request.asset.assetId) this.attachmentAssets.delete(key)
    }
    // Missing means it was already deleted: cleanup is idempotent.
  }

  /** Rejects the next PR create that is not adopted from an open PR. */
  rejectNextOpenPr(status: number, forgeMessage: string, forge = 'Fake'): void {
    this.openPrRejections.push({ status, forgeMessage, forge })
  }

  failNextClosePr(message: string): void {
    this.closePrErrors.push(message)
  }

  failNextDeleteBranch(message: string): void {
    this.deleteBranchErrors.push(message)
  }

  hasPublishedBranch(branch: string): boolean {
    return this.publishedBranches.has(branch)
  }

  /** Move the PR head to exercise --match-head-commit race rejection. */
  setPrHeadSha(number: number, headSha: string): void {
    this.assertPr(number)
    this.headShas.set(number, headSha)
  }

  /** Seed native state without journaling a forge call. */
  setAutoMergeState(number: number, enabled: boolean): void {
    this.assertPr(number)
    this.autoMerge.set(number, enabled)
    if (!enabled) this.armed.delete(number)
  }

  /** Arm native auto-merge with exactly this method and message, as a human
   * enabling it in the GitHub UI would. */
  armAutoMerge(number: number, request: FakeArmedRequest): void {
    this.assertPr(number)
    this.autoMerge.set(number, true)
    this.armed.set(number, { ...request })
  }

  /** The modelled armed request; undefined when disabled or a legacy arm. */
  armedAutoMerge(number: number): FakeArmedRequest | undefined {
    const request = this.armed.get(number)
    return request && { ...request }
  }

  /** Edit the PR title or body. This changes GitHub's fresh default message,
   * never the message of an already-armed request. */
  editPr(number: number, edit: { title?: string; body?: string }): void {
    this.assertPr(number)
    const metadata = this.metadata.get(number)!
    if (edit.title !== undefined) metadata.title = edit.title
    if (edit.body !== undefined) metadata.body = edit.body
  }

  /** The identity squash request GitHub would arm for these options now:
   * fresh viewer defaults plus the build trailer. */
  expectedIdentity(number: number, options: BuildLandingOptions): FakeArmedRequest {
    this.assertPr(number)
    const { title, body } = this.metadata.get(number)!
    const links = this.closesIssues === true ? (options.issueLinks ?? []) : []
    return {
      method: 'SQUASH',
      headline: neutralizeClosingReferences(`${title} (#${number})`, links),
      body: landingMessage(body, options.buildSlug, links),
    }
  }

  private identityMatches(number: number, options: BuildLandingOptions): boolean {
    const armed = this.armed.get(number)
    if (armed === undefined) return true
    const expected = this.expectedIdentity(number, options)
    return (
      armed.method === expected.method &&
      armed.headline === expected.headline &&
      armed.body.trimEnd() === expected.body.trimEnd()
    )
  }

  /** Inspect native state in seam/integration assertions. */
  isAutoMergeEnabled(number: number): boolean {
    this.assertPr(number)
    return this.autoMerge.get(number) ?? false
  }

  /** Seed a remote branch head for the optional checkout-less read seam. */
  seedBranch(branch: string, sha: string): void {
    this.remoteBranches.set(branch, sha)
  }

  /** Seed file content readable at a given ref (sha or branch name). */
  seedFile(ref: string, path: string, content: string): void {
    this.files.set(`${ref}\0${path}`, content)
  }

  private readonly commitParents = new Map<string, string[]>()

  seedCommit(sha: string, parents: string[] = []): void {
    this.commitParents.set(sha, parents)
  }

  async isCommitAncestor(ancestor: string, descendant: string): Promise<boolean> {
    if (ancestor === descendant) return true
    const pending = [descendant]
    const seen = new Set<string>()
    while (pending.length) {
      const sha = pending.pop()!
      if (sha === ancestor) return true
      if (seen.has(sha)) continue
      seen.add(sha)
      const parents = this.commitParents.get(sha)
      if (!parents) throw new Error(`FakeForge: unknown ancestry for ${sha}`)
      pending.push(...parents)
    }
    return false
  }

  async remoteBranchSha(branch: string): Promise<string> {
    const sha = this.remoteBranches.get(branch)
    if (sha === undefined) throw new Error(`FakeForge: unknown remote branch ${branch}`)
    return sha
  }

  async remoteBranchExists(branch: string): Promise<boolean> {
    return this.remoteBranches.has(branch)
  }

  /** Seed `commit`'s tree from `files` (see `fakeTree`). */
  seedTree(commit: string, files: Record<string, FakeTreeFile>): ForgeTreeEntry[] {
    const { entries, blobs } = fakeTree(files)
    this.trees.set(commit, entries)
    for (const [oid, bytes] of blobs) this.blobs.set(oid, bytes)
    return entries
  }

  /** Repository hooks by id, with the secret last written to each. */
  readonly webhooks = new Map<string, import('../types').ForgeWebhook & { secret: string }>()
  /** What `inspectWebhooks` reports this credential may do. */
  webhookAccess: 'manage' | 'unknown' | 'denied' = 'manage'
  /** A credential that reads hooks but whose writes and pings are refused. */
  denyWebhookWrites = false
  webhookInspections = 0
  readonly webhookPings: string[] = []
  readonly webhookWrites: { kind: 'create' | 'update'; id: string; secret: string }[] = []
  private readonly webhookPingErrors: string[] = []
  private nextWebhookId = 1

  failNextWebhookPing(message: string): void {
    this.webhookPingErrors.push(message)
  }

  private webhookList(): import('../types').ForgeWebhook[] {
    return [...this.webhooks.values()].map(({ secret: _secret, ...hook }) =>
      structuredClone({ ...hook, events: [...hook.events] }),
    )
  }

  async inspectWebhooks(): Promise<import('../types').ForgeWebhookInspection> {
    this.webhookInspections++
    if (this.webhookAccess === 'denied')
      return { access: 'denied', detail: 'fake token cannot manage webhooks', webhooks: [] }
    return { access: this.webhookAccess, webhooks: this.webhookList() }
  }

  async ensureWebhook(spec: import('../types').ForgeWebhookSpec): Promise<{
    outcome: 'created' | 'updated' | 'verified'
    webhook: import('../types').ForgeWebhook
  }> {
    if (this.webhookAccess === 'denied') throw new ForgeWebhookDenied('fake token refused')
    const existing = findWebhookByUrl(this.webhookList(), spec.url)
    if (existing !== undefined && webhookDrift(existing, spec).length === 0 && !spec.secret)
      return { outcome: 'verified', webhook: existing }
    if (!spec.secret) throw new ForgeWebhookSecretRequired(spec.url)
    if (this.denyWebhookWrites) throw new ForgeWebhookDenied('fake token refused the write')
    const id = existing?.id ?? String(this.nextWebhookId++)
    this.webhooks.set(id, {
      id,
      url: spec.url,
      contentType: spec.contentType,
      events: [...spec.events],
      active: true,
      sslVerification: true,
      secret: spec.secret,
    })
    this.webhookWrites.push({ kind: existing ? 'update' : 'create', id, secret: spec.secret })
    return {
      outcome: existing ? 'updated' : 'created',
      webhook: findWebhookByUrl(this.webhookList(), spec.url)!,
    }
  }

  async pingWebhook(id: string): Promise<void> {
    if (this.webhookAccess === 'denied' || this.denyWebhookWrites)
      throw new ForgeWebhookDenied('fake token refused the ping')
    const error = this.webhookPingErrors.shift()
    if (error !== undefined) throw new Error(error)
    if (!this.webhooks.has(id)) throw new ForgeWebhookDenied(`no hook ${id}`)
    this.webhookPings.push(id)
  }

  async readTree(commit: string): Promise<ForgeTreeEntry[]> {
    this.treeReads.push(commit)
    const directory = this.unlistable.get(commit)
    if (directory !== undefined) throw new ForgeTreeUnlistable(directory)
    // An unseeded commit is a repository with no agent context.
    return structuredClone(this.trees.get(commit) ?? [])
  }

  async readBlob(oid: string): Promise<Uint8Array> {
    this.blobReads.push(oid)
    const bytes = this.blobs.get(oid)
    if (bytes === undefined) throw new Error(`FakeForge: unknown blob ${oid}`)
    return new Uint8Array(bytes)
  }

  async readFile(path: string, ref?: string): Promise<string> {
    const key = `${ref ?? 'default'}\0${path}`
    const content = this.files.get(key)
    if (content === undefined)
      throw new Error(`FakeForge: no file ${path} at ref ${ref ?? 'default'}`)
    return content
  }

  async confirmPublication(_workspacePath: string, branch: string, sha: string): Promise<boolean> {
    return this.remoteBranches.get(branch) === sha
  }

  async pushBranch(workspacePath: string, branch: string, sha?: string): Promise<void> {
    this.pushes.push({ workspacePath, branch })
    this.publishedBranches.add(branch)
    this.remoteBranches.set(
      branch,
      sha ?? (typeof this.headSha === 'string' ? this.headSha : this.headSha(this.nextNumber)),
    )
  }

  async closePr(workspacePath: string, number: number): Promise<ClosePrResult> {
    this.closePrCalls.push({ workspacePath, number })
    const error = this.closePrErrors.shift()
    if (error !== undefined) throw new Error(error)
    const state = this.prs.get(number)
    if (state === undefined) throw new Error(`FakeForge: unknown PR #${number}`)
    if (state.state === 'merged') return state
    if (state.state === 'open') this.prs.set(number, { state: 'closed' })
    return { state: 'closed' }
  }

  async deleteBranch(workspacePath: string, branch: string): Promise<void> {
    this.deleteBranchCalls.push({ workspacePath, branch })
    const error = this.deleteBranchErrors.shift()
    if (error !== undefined) throw new Error(error)
    this.publishedBranches.delete(branch)
    this.remoteBranches.delete(branch)
  }

  async openPr(opts: {
    workspacePath: string
    head: string
    base: string
    title: string
    body: string
    mergeMessage?: string
    issueLinks?: readonly IssueLink[]
  }): Promise<PrRef> {
    // Idempotent by head branch, mirroring GitHubForge (SPEC §8.7).
    for (let i = this.opened.length - 1; i >= 0; i -= 1) {
      const number = i + 1
      if (this.opened[i]!.head !== opts.head || this.opened[i]!.base !== opts.base) continue
      if (this.prs.get(number)?.state !== 'open') continue
      const adopted = this.opened[i]!
      const links = this.closesIssues === true ? (opts.issueLinks ?? []) : []
      if (links.length > 0) {
        // Converge like GitHubForge: neutralize the kept title and recompose
        // the body's keyword lines; the merge message is never replaced.
        this.issueLinkAdoptions.push({ number, issueLinks: links.map((link) => ({ ...link })) })
        adopted.title = neutralizeClosingReferences(adopted.title, links)
        adopted.body = withIssueKeywords(adopted.body, links, { trailers: false })
      }
      return {
        number,
        url: `https://fake.forge/pr/${number}`,
        headSha: this.headShas.get(number)!,
      }
    }
    this.openPrAttempts += 1
    const rejection = this.openPrRejections.shift()
    if (rejection !== undefined)
      throw new ForgeRejection(rejection.forgeMessage, {
        forge: rejection.forge,
        status: rejection.status,
        forgeMessage: rejection.forgeMessage,
      })
    const number = this.nextNumber++
    const { issueLinks, ...record } = opts
    const links = this.closesIssues === true ? (issueLinks ?? []) : []
    this.opened.push({
      ...record,
      title: neutralizeClosingReferences(record.title, links),
      body: withIssueKeywords(record.body, links, { trailers: false }),
      ...(record.mergeMessage !== undefined
        ? { mergeMessage: withIssueKeywords(record.mergeMessage, links) }
        : {}),
    })
    this.registerPr(number, { state: 'open', mergeable: null })
    this.metadata.set(number, { title: this.opened.at(-1)!.title, body: this.opened.at(-1)!.body })
    return {
      number,
      url: `https://fake.forge/pr/${number}`,
      headSha: this.headShas.get(number)!,
    }
  }

  async getPrState(workspacePath: string, number: number): Promise<PrState> {
    this.getPrStateCalls.push({ workspacePath, number })
    const state = this.prs.get(number)
    if (!state) throw new Error(`FakeForge: unknown PR #${number}`)
    return state.state === 'open'
      ? { ...state, nativeAutoMerge: state.nativeAutoMerge ?? this.isAutoMergeEnabled(number) }
      : state
  }

  async setAutoMerge(
    workspacePath: string,
    number: number,
    enabled: boolean,
    options?: BuildLandingOptions,
  ): Promise<AutoMergeResult> {
    if (enabled && options !== undefined) this.buildSlugs.set(number, options.buildSlug)
    this.assertPr(number)
    const currentlyEnabled = this.autoMerge.get(number) ?? false

    if (enabled && currentlyEnabled && options !== undefined) {
      this.identityReads.push(number)
      if (!this.identityMatches(number, options))
        return this.repairIdentity(workspacePath, number, options)
    }
    if (!enabled || currentlyEnabled) {
      const changed = currentlyEnabled !== enabled
      this.autoMerge.set(number, enabled)
      if (!enabled) this.armed.delete(number)
      this.autoMergeCalls.push({ workspacePath, number, enabled, changed })
      return { kind: 'applied' }
    }

    const mergeState = this.mergeStates.get(number) ?? 'UNKNOWN'
    if (enabled && options?.polling === true && !this.mergeClear(number)) {
      this.pollingFastPath += 1
      return {
        kind: 'polling',
        headSha: this.headShas.get(number)!,
        clear: false,
        detail: `Fake GraphQL is unavailable; PR #${number} reports ${mergeState}`,
      }
    }
    const gate = this.gates.get(number) ?? this.defaultGatePresence
    if (
      options !== undefined &&
      this.mergeQueues.get(number) === 'rule' &&
      typeof gate !== 'object' &&
      !this.graphqlAvailable()
    ) {
      this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
      return {
        kind: 'human-merge',
        cause: 'merge-queue-rule',
        detail: 'Fake GraphQL is unavailable and the base requires its merge queue (ruleset)',
      }
    }
    if (typeof gate === 'object') {
      this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
      return { kind: 'deferred', reason: gate }
    }
    const disposition = classifyAutoMergeEnable(mergeState, gate)
    if (
      options !== undefined &&
      disposition.kind !== 'direct' &&
      !this.graphqlAvailable() &&
      this.queueActivity(number)
    ) {
      this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
      return {
        kind: 'human-merge',
        cause: 'merge-queue-activity',
        detail: 'Fake GraphQL is unavailable and the base reports merge-queue merges',
      }
    }
    switch (disposition.kind) {
      case 'native': {
        if (options !== undefined && !this.graphqlAvailable()) {
          this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
          return {
            kind: 'polling',
            headSha: this.headShas.get(number)!,
            clear: this.mergeClear(number),
            detail: `Fake GraphQL is unavailable; PR #${number} reports ${mergeState}`,
          }
        }
        const reason = this.nativeDeferrals.get(number)
        if (reason !== undefined) {
          this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
          return { kind: 'deferred', reason }
        }
        if (options?.canApply !== undefined && !(await options.canApply()))
          return { kind: 'deferred' }
        if (options !== undefined) this.graphqlRequests += 1
        this.autoMerge.set(number, true)
        const armed = options && this.expectedIdentity(number, options)
        if (armed) this.armed.set(number, armed)
        this.autoMergeCalls.push({
          workspacePath,
          number,
          enabled: true,
          changed: true,
          ...(armed ? { armed: { ...armed } } : {}),
        })
        return { kind: 'applied' }
      }
      case 'direct':
        this.autoMergeCalls.push({
          workspacePath,
          number,
          enabled: true,
          changed: false,
        })
        return { kind: 'ungated', headSha: this.headShas.get(number)! }
      case 'deferred':
        this.autoMergeCalls.push({
          workspacePath,
          number,
          enabled: true,
          changed: false,
        })
        return { kind: 'deferred' }
      case 'error':
        this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
        return {
          kind: 'deferred',
          reason: { code: 'unproven-gate-state', detail: disposition.reason },
        }
    }
  }

  /** Replace a mismatched armed request in GitHub's order: gate inspection,
   * then the consent check, then disable and re-arm with the identity. */
  private async repairIdentity(
    workspacePath: string,
    number: number,
    options: BuildLandingOptions,
  ): Promise<AutoMergeResult> {
    const gate = this.gates.get(number) ?? this.defaultGatePresence
    const reason = typeof gate === 'object' ? gate : this.nativeDeferrals.get(number)
    if (reason !== undefined) {
      this.autoMergeCalls.push({ workspacePath, number, enabled: true, changed: false })
      return { kind: 'deferred', reason }
    }
    if (options.canApply !== undefined && !(await options.canApply())) return { kind: 'deferred' }
    const armed = this.expectedIdentity(number, options)
    this.armed.set(number, armed)
    this.autoMergeCalls.push({
      workspacePath,
      number,
      enabled: true,
      changed: true,
      armed: { ...armed },
    })
    return { kind: 'applied' }
  }

  async squashMerge(
    workspacePath: string,
    number: number,
    expectedHeadSha: string,
    options?: BuildLandingOptions,
  ): Promise<void> {
    this.assertPr(number)
    const error = this.squashErrors.get(number)
    if (error !== undefined) throw new Error(error)

    const state = this.prs.get(number)!
    if (state.state !== 'open' || state.mergeable !== true) {
      throw new Error(`FakeForge: PR #${number} is not positively mergeable`)
    }
    const actualHeadSha = this.headShas.get(number)!
    if (actualHeadSha !== expectedHeadSha) {
      throw new Error(
        `FakeForge: PR #${number} head changed (expected ${expectedHeadSha}, found ${actualHeadSha})`,
      )
    }
    const gate = this.gates.get(number) ?? this.defaultGatePresence
    if (typeof gate === 'object') throw new Error(gate.detail)
    if (options?.requireClearState === true) {
      // The polling route's gated squash: clear state, queue evidence, then
      // consent immediately before the merge request.
      if (!this.mergeClear(number))
        throw new Error(`FakeForge: PR #${number} is no longer reported clear to merge`)
      if (this.queueActivity(number))
        throw new ForgeMergeQueueRejection('Fake base reports merge-queue merges', {
          forge: 'Fake',
          forgeMessage: 'Fake base reports merge-queue merges',
        })
      if (options.canApply !== undefined && !(await options.canApply())) return
      const refusal = this.mergeRefusals.get(number)
      if (refusal !== undefined)
        throw new ForgeRejection(`Fake refused to merge PR #${number}: ${refusal}`, {
          forge: 'Fake',
          status: 405,
          forgeMessage: refusal,
        })
    } else {
      if (gate !== 'absent') {
        throw new Error(`FakeForge: PR #${number} is protected by a merge-blocking gate`)
      }
      const disposition = classifyAutoMergeEnable(this.mergeStates.get(number) ?? 'UNKNOWN', gate)
      if (disposition.kind !== 'direct') {
        throw new Error(`FakeForge: PR #${number} is no longer direct-merge eligible`)
      }
    }

    this.squashMergeCalls.push({
      workspacePath,
      number,
      expectedHeadSha,
      ...(options === undefined ? {} : { buildSlug: options.buildSlug }),
    })
    const message = this.opened[number - 1]?.mergeMessage ?? this.opened[number - 1]?.body ?? ''
    this.commitMessages.set(
      this.resolveMergeSha(number),
      options === undefined
        ? message
        : landingMessage(
            message,
            options.buildSlug,
            this.closesIssues === true ? (options.issueLinks ?? []) : [],
          ),
    )
    this.prs.set(number, { state: 'merged', sha: this.resolveMergeSha(number) })
  }

  async readCommitMessage(_workspacePath: string, sha: string): Promise<string> {
    return this.commitMessages.get(sha) ?? ''
  }

  async containsBuild(_workspacePath: string, branch: string, buildSlug: string): Promise<boolean> {
    const sha = this.remoteBranches.get(branch)
    if (sha === undefined) throw new Error(`FakeForge: unknown branch ${branch}`)
    return hasBuildTrailer(await this.readCommitMessage(_workspacePath, sha), buildSlug)
  }

  async commentOnPr(workspacePath: string, number: number, body: string): Promise<void> {
    this.assertPr(number)
    const marker = findSummaryMarker(body)
    const existing =
      marker === undefined
        ? undefined
        : this.comments.find(
            (comment) =>
              comment.number === number &&
              comment.workspacePath === workspacePath &&
              findSummaryMarker(comment.body) === marker,
          )
    if (existing !== undefined) existing.body = body
    else this.comments.push({ workspacePath, number, body })
  }
}
