import { hostedRequestedIds, MAX_TICKET_NUMBER } from '@defrex/autobuild/hosted-tickets'
import {
  orderStates,
  resolveState,
  validateStateName,
  validateStatePurpose,
} from '@defrex/autobuild/hosted-tickets'
import { seedTicketStates, lockTicketStates, readTicketStateCounts } from './ticket-states'
import {
  searchTerms,
  TICKET_COMPLETION_SCAN_LIMIT,
  TicketCompletionRangeTooBroad,
  TicketRevisionConflict,
  usesCompletionCriteria,
  TicketSearchCursorInvalid,
  TicketSearchUnsupported,
} from '@defrex/autobuild/hosted-tickets'
import type { SQL } from 'bun'
import { sharedPostgresPool } from './pool'
import { normalizeIssueLinks } from '@defrex/autobuild/plugin-sdk'
import type {
  DependencyState,
  IssueLink,
  Ticket,
  TicketCreateOptions,
  TicketDraft,
  TicketListing,
  TicketPage,
  TicketPageCriteria,
  TicketPageListing,
  TicketSearchHit,
  TicketSearchPage,
  TicketSearchQuery,
  TicketSource,
  TicketUpdate,
  TicketStateCount,
  TicketStateInfo,
  TicketMutation,
} from '@defrex/autobuild/plugin-sdk'
import { validateTicketUpdate } from '@defrex/autobuild/ticket-update'
import { assertTicketSchema } from './schema'

/** A stored level other than `normal`; anything else reads normal. */
function storedLevel(value: unknown): 'urgent' | 'high' | 'low' | undefined {
  return value === 'urgent' || value === 'high' || value === 'low' ? value : undefined
}
import { PlanRetryRunner, type Exec } from './retry'

type Row = Record<string, unknown>

export interface PostgresTicketLifecycle {
  triage: string
  ready: string
  doing: string
  done: string
}

export interface PostgresTicketContext {
  repo: string
  teamKey: string
  lifecycle: PostgresTicketLifecycle
  proposalState?: string
  claimedState?: string
  createState?: string
  /** Optional roles seeded when missing, matched case-insensitively onto an
   * existing state of the same name. */
  backlogState?: string
  rejectedState?: string
}

/** The ICU root collation's missing-collation failure (SQLSTATE 42704). */
function isMissingIcuCollation(error: unknown): boolean {
  const code =
    (error as { errno?: string } | null)?.errno ?? (error as { code?: string } | null)?.code
  return code === '42704' && error instanceof Error && error.message.includes('und-x-icu')
}

function requiredState(value: string, label: string): string {
  if (!value.trim()) throw new Error(`${label} must be nonblank`)
  return value
}

function strings(value: unknown): string[] {
  return Array.isArray(value) ? value.map(String) : []
}

/** The row's jsonb issue-link set; drivers may return it parsed or as text. */
function issueLinksOf(row: Row): IssueLink[] {
  const value = typeof row.issue_links === 'string' ? JSON.parse(row.issue_links) : row.issue_links
  return normalizeIssueLinks(value ?? [])
}

/** Shared database handle; request-specific source views never retain another
 * repository's identity or lifecycle policy. */
export class PostgresTicketDatabase {
  private readonly retry = new PlanRetryRunner()

  constructor(readonly sql: SQL) {}

  source(context: PostgresTicketContext): PostgresTicketSource {
    return new PostgresTicketSource(this.sql, context, context.lifecycle, this.retry)
  }

  close(): Promise<void> {
    return this.sql.close()
  }
}

export async function openPostgresTicketDatabase(url: string): Promise<PostgresTicketDatabase> {
  const sql = sharedPostgresPool(url)
  try {
    await assertTicketSchema(sql)
    return new PostgresTicketDatabase(sql)
  } catch (error) {
    await sql.close()
    throw error
  }
}

export class PostgresTicketSource implements TicketSource {
  readonly name = 'database'
  readonly integrationTree = true
  readonly issueLinks = true
  readonly priority = true
  /** `listPage` honours completion filters with a capped range scan. */
  readonly completionPaging = true
  private readonly teamKey: string
  private readonly repo: string
  private readonly claimedState: string
  private readonly createState: string
  private readonly configured: string[]
  private readonly roleStates: string[]

  constructor(
    private readonly sql: SQL,
    context: PostgresTicketContext,
    private readonly lifecycle: PostgresTicketLifecycle,
    /** Optional trailing parameter so the exported constructor stays
     * signature-compatible; a fresh runner keeps the per-instance marker
     * namespace when no pool owner supplies one. */
    private readonly retry: PlanRetryRunner = new PlanRetryRunner(),
  ) {
    if (!context.repo.trim()) throw new Error('ticket repo must be nonblank')
    this.teamKey = context.teamKey
    this.repo = context.repo
    this.configured = Array.from(
      new Set(
        [
          ...Object.values(lifecycle),
          context.claimedState ?? lifecycle.doing,
          context.createState ?? lifecycle.triage,
          context.proposalState ?? lifecycle.triage,
        ].map((value) => requiredState(value, 'ticket state')),
      ),
    )
    this.roleStates = [context.backlogState, context.rejectedState]
      .filter((value) => value !== undefined)
      .map((value) => requiredState(value, 'ticket state'))
    this.claimedState = context.claimedState ?? lifecycle.doing
    this.createState = context.createState ?? lifecycle.triage
  }

  private seed(q: Exec): Promise<void> {
    return seedTicketStates(q, this.repo, this.configured, this.roleStates)
  }

  private lifecycleOrder(): string[] {
    return [this.lifecycle.triage, this.lifecycle.ready, this.lifecycle.doing, this.lifecycle.done]
  }

  /** Every state with its ticket count, from the trigger-maintained
   * `ab_ticket_state_counts`: O(states), never a read of `ab_tickets`. */
  private async states(q: Exec): Promise<TicketStateInfo[]> {
    await this.seed(q)
    const rows: Row[] = await q`SELECT s.name, s.about, COALESCE(c.tickets, 0)::integer AS tickets
      FROM ab_ticket_states s
      LEFT JOIN ab_ticket_state_counts c ON c.repo = s.repo AND c.state = s.name
      WHERE s.repo = ${this.repo}`
    const infos = rows.map((row) => ({
      name: String(row.name),
      tickets: Number(row.tickets),
      ...(row.about === null ? {} : { about: String(row.about) }),
    }))
    return orderStates(
      infos.map((s) => s.name),
      this.lifecycleOrder(),
    ).map((name) => infos.find((s) => s.name === name)!)
  }

  async listStates(): Promise<TicketStateInfo[]> {
    return this.retry.tx(this.sql, (q) => this.states(q))
  }

  async countStates(names: readonly string[]): Promise<TicketStateCount[]> {
    return this.retry.tx(this.sql, (q) =>
      readTicketStateCounts(q, this.repo, this.configured, names, this.roleStates),
    )
  }

  async addState(
    name: string,
    opts: { about?: string } = {},
  ): Promise<{ state: TicketStateInfo; created: boolean }> {
    validateStateName(name, 'database ticket source')
    const about = validateStatePurpose(opts.about, 'database ticket source')
    return this.retry.tx(this.sql, async (q) => {
      await lockTicketStates(q, this.repo)
      const states = await this.states(q)
      const clash = states.find((s) => s.name.toLowerCase() === name.toLowerCase())
      if (clash)
        throw new Error(
          `database ticket source: state "${name}" already exists as "${clash.name}"; state names are compared case-insensitively`,
        )
      await q`INSERT INTO ab_ticket_states (repo, name, about) VALUES (${this.repo}, ${name}, ${about ?? null})`
      return {
        state: { name, tickets: 0, ...(about === undefined ? {} : { about }) },
        created: true,
      }
    })
  }

  /** Resolve a state name from the project's state names only; it never
   * reads `ab_tickets`. */
  private async state(q: Exec, name: string): Promise<string> {
    await this.seed(q)
    const names = (await q`SELECT name FROM ab_ticket_states WHERE repo = ${this.repo}`).map(
      (row) => String(row.name),
    )
    return resolveState(name, orderStates(names, this.lifecycleOrder()), 'database ticket source')
  }

  private async blockers(executor: Exec, id: string): Promise<string[]> {
    const rows: Row[] = await executor`SELECT t.readable_id AS blocker_id FROM ab_ticket_blockers b
      JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id
      WHERE b.repo = ${this.repo} AND b.ticket_id = ${id} ORDER BY t.readable_id`
    return rows.map((row) => String(row.blocker_id))
  }

  private async record(executor: Exec, row: Row): Promise<Ticket> {
    const id = String(row.id)
    const title = String(row.title)
    const blockedBy =
      row.blockers === undefined ? await this.blockers(executor, id) : strings(row.blockers)
    const issueLinks = issueLinksOf(row)
    const resolved = String(row.state) === this.lifecycle.done
    // A done row written before resolved_at existed completes at updated_at.
    const completedAt = row.resolved_at ?? row.updated_at
    let target: { id: string; title?: string } | undefined
    if (row.target_id != null) {
      if (row.target_readable_id != null) {
        target = {
          id: String(row.target_readable_id),
          ...(row.target_title != null ? { title: String(row.target_title) } : {}),
        }
      } else {
        const parent = await this.require(executor, String(row.target_id), 'target')
        target = { id: String(parent.readable_id), title: String(parent.title) }
      }
    }
    return {
      ref: { source: this.name, id: String(row.readable_id), title },
      revision: String(row.revision),
      ...(row.creation_key !== null && row.creation_key !== undefined
        ? { creationKey: String(row.creation_key) }
        : {}),
      kind: row.kind === 'node' ? 'node' : 'work',
      ...(target === undefined
        ? {}
        : {
            target: target.id,
            ...(target.title !== undefined ? { targetTitle: target.title } : {}),
          }),
      title,
      body: String(row.body),
      state: String(row.state),
      resolved,
      ...(resolved && completedAt != null
        ? { resolvedAt: new Date(completedAt as string | Date).toISOString() }
        : {}),
      labels: strings(row.labels),
      ...(blockedBy.length > 0 ? { blockedBy } : {}),
      ...(issueLinks.length > 0 ? { issueLinks } : {}),
      ...(storedLevel(row.priority) !== undefined ? { priority: storedLevel(row.priority) } : {}),
    }
  }

  private async lookup(executor: Exec, id: string, lock = false): Promise<Row | undefined> {
    const rows: Row[] = lock
      ? await executor`SELECT *, revision::text AS revision FROM ab_tickets WHERE repo = ${this.repo} AND (id = ${id} OR lower(readable_id) = lower(${id})) FOR UPDATE`
      : await executor`SELECT *, revision::text AS revision FROM ab_tickets WHERE repo = ${this.repo} AND (id = ${id} OR lower(readable_id) = lower(${id}))`
    return rows[0]
  }

  private async require(executor: Exec, id: string, operation: string, lock = false): Promise<Row> {
    const row = await this.lookup(executor, id, lock)
    if (!row) throw new Error(`database ticket source: ${operation} on unknown ticket "${id}"`)
    return row
  }

  listAll(): Promise<TicketListing> {
    return this.listReady({})
  }

  /** Every ticket in every state targeting the node whose readable id is
   * exactly `nodeId`, in one statement on the readable-id and
   * `(repo, target_id)` indexes: O(children), whatever the project holds. */
  async listTargeting(nodeId: string): Promise<TicketListing> {
    return this.retry.run(this.sql, async (q) => {
      // `lower()` lets the unique readable-id index serve the lookup; the exact
      // match keeps the result equal to the listing filtered by `target`.
      const rows: Row[] = await q`SELECT ab_tickets.*, revision::text AS revision,
        (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_readable_id,
        (SELECT t.title FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_title,
        ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = ab_tickets.repo AND b.ticket_id = ab_tickets.id ORDER BY t.readable_id) AS blockers
        FROM ab_tickets
        WHERE repo = ${this.repo}
          AND target_id = (SELECT n.id FROM ab_tickets n
            WHERE n.repo = ${this.repo} AND lower(n.readable_id) = lower(${nodeId})
              AND n.readable_id = ${nodeId})
        ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, created_at, id`
      // Sequential for the same pinned-connection reason as `listReady`.
      const tickets: Ticket[] = []
      for (const row of rows) tickets.push(await this.record(q, row))
      return { tickets, diagnostics: [] }
    })
  }

  // Creates and metadata mutations take this project lock before any ticket row
  // lock, so ancestor validation cannot race reparenting or node demotion.
  private async graphLock(q: Exec): Promise<void> {
    await q`INSERT INTO ab_ticket_counters (repo, last_number) VALUES (${this.repo}, 0) ON CONFLICT DO NOTHING`
    await q`SELECT last_number FROM ab_ticket_counters WHERE repo = ${this.repo} FOR UPDATE`
  }

  private async tree(
    q: Exec,
    row: Row | undefined,
    patch: TicketDraft | TicketUpdate,
  ): Promise<string | null> {
    if (patch.kind !== undefined && patch.kind !== 'work' && patch.kind !== 'node')
      throw new Error('kind must be work or node')
    if (typeof patch.target === 'string' && !patch.target.trim())
      throw new Error('target must not be blank')
    if (row && row.kind === 'node' && patch.kind === 'work') {
      const children: Row[] =
        await q`SELECT readable_id FROM ab_tickets WHERE repo = ${this.repo} AND target_id = ${String(row.id)} LIMIT 1`
      if (children.length)
        throw new Error(`cannot demote node: ticket ${children[0]!.readable_id} targets it`)
    }
    if (patch.target === undefined) return row?.target_id == null ? null : String(row.target_id)
    if (patch.target === null) return null
    const seen = new Set(row ? [String(row.id)] : [])
    let next: string | null = patch.target
    let target: string | null = null
    while (next !== null) {
      const ancestor = await this.require(q, next, 'target')
      if (ancestor.kind !== 'node') throw new Error(`target ${next} is not a node`)
      const key = String(ancestor.id)
      if (seen.has(key)) throw new Error(`target ${next} would create a cycle`)
      seen.add(key)
      target ??= key
      next = ancestor.target_id == null ? null : String(ancestor.target_id)
    }
    return target
  }

  async listPage(criteria: TicketPageCriteria, page: TicketPage): Promise<TicketPageListing> {
    const offset = page.offset ?? 0
    if (!Number.isInteger(page.limit) || page.limit < 0 || !Number.isInteger(offset) || offset < 0)
      throw new Error('ticket page limit and offset must be nonnegative integers')
    if (usesCompletionCriteria(criteria, page)) return this.completionPage(criteria, page, offset)
    const labels = criteria.labels ?? []
    return this.retry.tx(this.sql, async (q) => {
      if (criteria.state === undefined) await this.seed(q)
      const state = criteria.state === undefined ? null : await this.state(q, criteria.state)
      const counts: Row[] = await q`SELECT count(*)::text AS total FROM ab_tickets
        WHERE repo = ${this.repo} AND (${state}::text IS NULL OR state = ${state})
          AND labels @> ${q.array(labels, 'text')}`
      const total = Number(counts[0]!.total)
      if (page.limit === 0) return { tickets: [], diagnostics: [], total }
      // `oldest` is dispatch order, matching `listReady`; `newest` is newest filed
      // first, independent of urgency, tie-broken by id.
      const rows: Row[] =
        page.order === 'newest'
          ? await q`SELECT ab_tickets.*, revision::text AS revision,
          (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_readable_id,
        (SELECT t.title FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_title,
          ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = ab_tickets.repo AND b.ticket_id = ab_tickets.id ORDER BY t.readable_id) AS blockers
          FROM ab_tickets WHERE repo = ${this.repo}
          AND (${state}::text IS NULL OR state = ${state}) AND labels @> ${q.array(labels, 'text')}
          ORDER BY created_at DESC, id DESC LIMIT ${page.limit} OFFSET ${offset}`
          : await q`SELECT ab_tickets.*, revision::text AS revision,
          (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_readable_id,
        (SELECT t.title FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_title,
          ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = ab_tickets.repo AND b.ticket_id = ab_tickets.id ORDER BY t.readable_id) AS blockers
          FROM ab_tickets WHERE repo = ${this.repo}
          AND (${state}::text IS NULL OR state = ${state}) AND labels @> ${q.array(labels, 'text')}
          ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, created_at, id LIMIT ${page.limit} OFFSET ${offset}`
      const tickets: Ticket[] = []
      for (const row of rows) tickets.push(await this.record(q, row))
      return { tickets, diagnostics: [], total }
    })
  }

  /** A completion page (`since`, `until`, `excludeLabels` or order
   * `completed`): one capped scan of the requested state and completion range
   * over `ab_tickets_completion_idx`, which examines at most
   * `TICKET_COMPLETION_SCAN_LIMIT + 1` rows and refuses past the cap, then one
   * window over the same capped scan. State resolution reads only state names.
   * Every statement keeps `repo` as parameter 1 and `state` as parameter 2. */
  private completionPage(
    criteria: TicketPageCriteria,
    page: TicketPage,
    offset: number,
  ): Promise<TicketPageListing> {
    for (const [name, value] of [
      ['since', criteria.since],
      ['until', criteria.until],
    ] as const)
      if (value !== undefined && Number.isNaN(Date.parse(value)))
        throw new Error(`database ticket source: ${name} must be an ISO-8601 timestamp`)
    if (criteria.state === undefined)
      throw new Error('database ticket source: completion filters require a state')
    const requested = criteria.state
    const labels = criteria.labels ?? []
    const exclude = criteria.excludeLabels ?? []
    const ranged = criteria.since !== undefined || criteria.until !== undefined
    // Concrete infinities, not `IS NULL OR`, so a generic plan keeps index bounds.
    const lo = criteria.since === undefined ? '-infinity' : new Date(criteria.since).toISOString()
    const hi = criteria.until === undefined ? 'infinity' : new Date(criteria.until).toISOString()
    const scan = TICKET_COMPLETION_SCAN_LIMIT + 1
    return this.retry.tx(this.sql, async (q) => {
      const state = await this.state(q, requested)
      const done = state === this.lifecycle.done
      // Completion time exists only for done rows: nothing else can match a range.
      if (ranged && !done) return { tickets: [], diagnostics: [], total: 0 }
      // Parameters: repo, state, lo, hi, scan, labels, exclude.
      const counts: Row[] = await q`WITH scanned AS (
          SELECT labels FROM ab_tickets
          WHERE repo = ${this.repo} AND state = ${state}
            AND COALESCE(resolved_at, updated_at) >= ${lo}::timestamptz
            AND COALESCE(resolved_at, updated_at) < ${hi}::timestamptz
          ORDER BY COALESCE(resolved_at, updated_at) DESC, ticket_number DESC
          LIMIT ${scan})
        SELECT count(*)::text AS scanned,
          count(*) FILTER (WHERE labels @> ${q.array(labels, 'text')} AND NOT labels && ${q.array(exclude, 'text')})::text AS total
        FROM scanned`
      if (Number(counts[0]!.scanned) > TICKET_COMPLETION_SCAN_LIMIT)
        throw new TicketCompletionRangeTooBroad(this.name, TICKET_COMPLETION_SCAN_LIMIT)
      const total = Number(counts[0]!.total)
      if (page.limit === 0) return { tickets: [], diagnostics: [], total }
      const order =
        page.order === 'completed' ? (done ? 'completed' : 'newest') : (page.order ?? 'oldest')
      // Parameters: repo, state, lo, hi, scan, labels, exclude, limit, offset.
      const rows: Row[] =
        order === 'completed'
          ? await q`WITH scanned AS (
          SELECT * FROM ab_tickets
          WHERE repo = ${this.repo} AND state = ${state}
            AND COALESCE(resolved_at, updated_at) >= ${lo}::timestamptz
            AND COALESCE(resolved_at, updated_at) < ${hi}::timestamptz
          ORDER BY COALESCE(resolved_at, updated_at) DESC, ticket_number DESC
          LIMIT ${scan})
        SELECT scanned.*, revision::text AS revision,
          (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = scanned.repo AND t.id = scanned.target_id) AS target_readable_id,
          (SELECT t.title FROM ab_tickets t WHERE t.repo = scanned.repo AND t.id = scanned.target_id) AS target_title,
          ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = scanned.repo AND b.ticket_id = scanned.id ORDER BY t.readable_id) AS blockers
        FROM scanned
        WHERE labels @> ${q.array(labels, 'text')} AND NOT labels && ${q.array(exclude, 'text')}
        ORDER BY COALESCE(resolved_at, updated_at) DESC, ticket_number DESC
        LIMIT ${page.limit} OFFSET ${offset}`
          : order === 'newest'
            ? await q`WITH scanned AS (
          SELECT * FROM ab_tickets
          WHERE repo = ${this.repo} AND state = ${state}
            AND COALESCE(resolved_at, updated_at) >= ${lo}::timestamptz
            AND COALESCE(resolved_at, updated_at) < ${hi}::timestamptz
          ORDER BY COALESCE(resolved_at, updated_at) DESC, ticket_number DESC
          LIMIT ${scan})
        SELECT scanned.*, revision::text AS revision,
          (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = scanned.repo AND t.id = scanned.target_id) AS target_readable_id,
          (SELECT t.title FROM ab_tickets t WHERE t.repo = scanned.repo AND t.id = scanned.target_id) AS target_title,
          ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = scanned.repo AND b.ticket_id = scanned.id ORDER BY t.readable_id) AS blockers
        FROM scanned
        WHERE labels @> ${q.array(labels, 'text')} AND NOT labels && ${q.array(exclude, 'text')}
        ORDER BY created_at DESC, id DESC
        LIMIT ${page.limit} OFFSET ${offset}`
            : await q`WITH scanned AS (
          SELECT * FROM ab_tickets
          WHERE repo = ${this.repo} AND state = ${state}
            AND COALESCE(resolved_at, updated_at) >= ${lo}::timestamptz
            AND COALESCE(resolved_at, updated_at) < ${hi}::timestamptz
          ORDER BY COALESCE(resolved_at, updated_at) DESC, ticket_number DESC
          LIMIT ${scan})
        SELECT scanned.*, revision::text AS revision,
          (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = scanned.repo AND t.id = scanned.target_id) AS target_readable_id,
          (SELECT t.title FROM ab_tickets t WHERE t.repo = scanned.repo AND t.id = scanned.target_id) AS target_title,
          ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = scanned.repo AND b.ticket_id = scanned.id ORDER BY t.readable_id) AS blockers
        FROM scanned
        WHERE labels @> ${q.array(labels, 'text')} AND NOT labels && ${q.array(exclude, 'text')}
        ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, created_at, id
        LIMIT ${page.limit} OFFSET ${offset}`
      const tickets: Ticket[] = []
      for (const row of rows) tickets.push(await this.record(q, row))
      return { tickets, diagnostics: [], total }
    })
  }

  /** Text search in exactly one bounded statement per page, state resolution
   * included: project-scoped, every term of `searchTerms(query.text)` in the
   * title or body, the state and label filters, a keyset cursor on the unique
   * `ticket_number` (newest first) and `LIMIT limit + 1`. It selects only hit
   * columns, so bodies never leave the database, and makes no per-hit read and
   * no seed write. `query.state` resolves as `listReady` resolves it (exact,
   * else one case-insensitive match) over the names a seed would leave:
   * existing states, configured lifecycle names, and role names no existing
   * state already holds case-insensitively. Unseeded names resolve without
   * being inserted. A server without the ICU root collation refuses with
   * `TicketSearchUnsupported` rather than answer differently from the shared
   * matcher. */
  async search(query: TicketSearchQuery): Promise<TicketSearchPage> {
    const after = this.searchCursor(query.cursor)
    const terms = searchTerms(query.text)
    const labels = query.labels ?? []
    const state = query.state ?? null
    // Roles fold onto each other as the seed folds them: first spelling wins.
    const roles = this.roleStates.filter(
      (name, index, all) =>
        all.findIndex((other) => other.trim().toLowerCase() === name.trim().toLowerCase()) ===
        index,
    )
    let rows: Row[]
    try {
      rows = await this.retry.run(
        this.sql,
        // `COLLATE "und-x-icu"` makes lower() ICU's root-locale full case
        // mapping, which is what JS toLowerCase does: the shared matcher for
        // terms, and `resolveState` and the seed for state names. The database
        // default (C or libc) folds differently. Keep every clause; the
        // Postgres search parity and state-parity tests expose the difference.
        // `strpos` keeps `%`, `_` and `\` literal, as `String.includes` does.
        (q) => q`WITH existing AS (SELECT name FROM ab_ticket_states WHERE repo = ${this.repo}),
        names AS (
          SELECT name FROM existing
          UNION SELECT c FROM unnest(${q.array(this.configured, 'text')}) AS c
          UNION SELECT r FROM unnest(${q.array(roles, 'text')}) AS r
            WHERE NOT EXISTS (SELECT 1 FROM existing e WHERE lower(btrim(e.name) COLLATE "und-x-icu") = lower(btrim(r) COLLATE "und-x-icu"))),
        resolved AS (
          SELECT CASE
            WHEN ${state}::text IS NULL THEN NULL
            WHEN EXISTS (SELECT 1 FROM names WHERE name = ${state}::text) THEN ${state}::text
            WHEN (SELECT count(*) FROM names WHERE lower(name COLLATE "und-x-icu") = lower(${state}::text COLLATE "und-x-icu")) = 1
              THEN (SELECT name FROM names WHERE lower(name COLLATE "und-x-icu") = lower(${state}::text COLLATE "und-x-icu"))
          END AS state,
          (${state}::text IS NULL
            OR EXISTS (SELECT 1 FROM names WHERE name = ${state}::text)
            OR (SELECT count(*) FROM names WHERE lower(name COLLATE "und-x-icu") = lower(${state}::text COLLATE "und-x-icu")) = 1) AS ok)
        SELECT r.ok,
          CASE WHEN r.ok THEN NULL ELSE ARRAY(SELECT name FROM names) END AS state_names,
          h.readable_id, h.title, h.hit_state, h.labels, h.kind, h.priority, h.search_number, h.target_readable_id
        FROM resolved r LEFT JOIN LATERAL (
          SELECT ab_tickets.readable_id, ab_tickets.title, ab_tickets.state AS hit_state,
            ab_tickets.labels, ab_tickets.kind, ab_tickets.priority, ab_tickets.ticket_number::text AS search_number,
            (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_readable_id
          FROM ab_tickets
          WHERE r.ok AND ab_tickets.repo = ${this.repo}
            AND (r.state IS NULL OR ab_tickets.state = r.state)
            AND ab_tickets.labels @> ${q.array(labels, 'text')}
            AND (${after}::bigint IS NULL OR ab_tickets.ticket_number < ${after}::bigint)
            AND NOT EXISTS (SELECT 1 FROM unnest(${q.array(terms, 'text')}) AS term
              WHERE strpos(lower(ab_tickets.title COLLATE "und-x-icu"), term) = 0
                AND strpos(lower(ab_tickets.body COLLATE "und-x-icu"), term) = 0)
          ORDER BY ab_tickets.ticket_number DESC LIMIT ${query.limit + 1}) h ON true
        ORDER BY h.search_number IS NULL, h.search_number::bigint DESC`,
      )
    } catch (error) {
      if (isMissingIcuCollation(error)) throw new TicketSearchUnsupported(this.name)
      throw error
    }
    const head = rows[0]
    if (head !== undefined && head.ok === false) {
      const names = orderStates(strings(head.state_names), [
        this.lifecycle.triage,
        this.lifecycle.ready,
        this.lifecycle.doing,
        this.lifecycle.done,
      ])
      // Raises listReady's own unknown or ambiguous state error.
      const resolved = resolveState(query.state!, names, 'database ticket source')
      // Unreachable while both sides fold with ICU's root locale; never answer
      // from a second statement, and never with a different state's hits.
      throw new Error(
        `database ticket source: state "${query.state}" resolves to "${resolved}" under JavaScript case folding but not under PostgreSQL's; search refused`,
      )
    }
    const hits = rows.filter((row) => row.readable_id !== null && row.readable_id !== undefined)
    const tickets: TicketSearchHit[] = hits.slice(0, query.limit).map((row) => ({
      id: String(row.readable_id),
      title: String(row.title),
      state: String(row.hit_state),
      labels: strings(row.labels),
      kind: row.kind === 'node' ? 'node' : 'work',
      ...(row.target_readable_id == null ? {} : { target: String(row.target_readable_id) }),
      ...(storedLevel(row.priority) !== undefined ? { priority: storedLevel(row.priority) } : {}),
    }))
    return {
      tickets,
      ...(hits.length > query.limit
        ? { cursor: String(hits[query.limit - 1]!.search_number) }
        : {}),
      diagnostics: [],
    }
  }

  /** The decimal `ticket_number` of the previous page's last hit. */
  private searchCursor(cursor: string | undefined): string | null {
    if (cursor === undefined) return null
    if (!/^[1-9]\d*$/.test(cursor) || BigInt(cursor) > MAX_TICKET_NUMBER)
      throw new TicketSearchCursorInvalid(this.name, cursor)
    return cursor
  }

  async listReady(criteria: { labels?: string[]; state?: string }): Promise<TicketListing> {
    const labels = criteria.labels ?? []
    return this.retry.tx(this.sql, async (q) => {
      if (criteria.state === undefined) await this.seed(q)
      const state = criteria.state === undefined ? null : await this.state(q, criteria.state)
      // Project targets in the listing statement to avoid per-record lookups.
      // Urgent, high, normal, then low, each in filing order, in one statement.
      const rows: Row[] = await q`SELECT *, revision::text AS revision,
        (SELECT t.readable_id FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_readable_id,
        (SELECT t.title FROM ab_tickets t WHERE t.repo = ab_tickets.repo AND t.id = ab_tickets.target_id) AS target_title,
        ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = ab_tickets.repo AND b.ticket_id = ab_tickets.id ORDER BY t.readable_id) AS blockers FROM ab_tickets
        WHERE repo = ${this.repo}
          AND (${state}::text IS NULL OR state = ${state})
          AND labels @> ${q.array(labels, 'text')}
        ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, created_at, id`
      // Sequential, not `Promise.all`: every statement of a body runs on one
      // pinned connection, and failure attribution (`Attempt.inFlight` in
      // `./retry`) requires the statements to be ordered.
      const tickets: Ticket[] = []
      for (const row of rows) tickets.push(await this.record(q, row))
      return { tickets, diagnostics: [] }
    })
  }

  async get(id: string): Promise<Ticket | null> {
    return this.retry.tx(this.sql, async (q) => {
      await this.seed(q)
      const rows: Row[] =
        await q`SELECT *, revision::text AS revision, ARRAY(SELECT t.readable_id FROM ab_ticket_blockers b JOIN ab_tickets t ON t.repo = b.repo AND t.id = b.blocker_id WHERE b.repo = ab_tickets.repo AND b.ticket_id = ab_tickets.id ORDER BY t.readable_id) AS blockers FROM ab_tickets WHERE repo = ${this.repo} AND (id = ${id} OR lower(readable_id) = lower(${id}))`
      if (!rows[0]) return null
      const ticket = await this.record(q, rows[0])
      const storageId = String(rows[0].id)
      const comments: Row[] = await q`SELECT body, created_at FROM ab_ticket_comments
        WHERE repo = ${this.repo} AND ticket_id = ${storageId}
        ORDER BY created_at ASC, seq ASC`
      return {
        ...ticket,
        comments: comments.map((row) => ({
          body: String(row.body),
          createdAt: new Date(row.created_at as string | Date).toISOString(),
        })),
      }
    })
  }

  async claim(id: string): Promise<boolean> {
    return this.retry.tx(this.sql, async (q) => {
      await this.seed(q)
      const row = await this.lookup(q, id)
      if (!row) return false
      const storageId = String(row.id)
      const rows: Row[] =
        await q`UPDATE ab_tickets SET state = ${this.claimedState}, revision = revision + 1,
        updated_at = ${new Date().toISOString()}
        WHERE repo = ${this.repo} AND id = ${storageId}
          AND state <> ${this.claimedState} AND state <> ${this.lifecycle.done} RETURNING id`
      return rows.length === 1
    })
  }

  async comment(id: string, body: string): Promise<void> {
    await this.retry.tx(this.sql, async (q) => {
      const storageId = String((await this.require(q, id, 'comment', true)).id)
      const tails: Row[] = await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM ab_ticket_comments
        WHERE repo = ${this.repo} AND ticket_id = ${storageId}`
      await q`INSERT INTO ab_ticket_comments (repo, ticket_id, seq, body, created_at)
        VALUES (${this.repo}, ${storageId}, ${Number(tails[0]?.seq ?? 0) + 1}, ${body}, ${new Date().toISOString()})`
    })
  }

  async transition(id: string, state: string): Promise<void> {
    await this.mutate(id, { kind: 'transition', state })
  }

  get requestedIds() {
    return hostedRequestedIds(this.teamKey)
  }

  async create(draft: TicketDraft, options: TicketCreateOptions = {}): Promise<Ticket> {
    if (!draft.title.trim()) throw new Error('database ticket create: title must be nonblank')
    if (!draft.body.trim() && options.requestedId === undefined)
      throw new Error('database ticket create: body must be nonblank')
    requiredState(this.teamKey, 'ticket teamKey')
    return this.retry.tx(this.sql, async (q) => {
      await this.graphLock(q)
      if (options.idempotencyKey !== undefined) {
        const adopted: Row[] = await q`SELECT *, revision::text AS revision FROM ab_tickets
          WHERE repo = ${this.repo} AND creation_key = ${options.idempotencyKey} FOR UPDATE`
        if (adopted[0]) return this.record(q, adopted[0])
      }
      const target = await this.tree(q, undefined, draft)
      const state = await this.state(q, options.state ?? this.createState)
      const blockers: string[] = []
      for (const blocker of draft.blockedBy ?? []) {
        blockers.push(String((await this.require(q, blocker, 'create blocker')).id))
      }
      const policy = hostedRequestedIds(this.teamKey)
      const kept =
        options.requestedId === undefined ? undefined : policy.preserve(options.requestedId)
      const rows: Row[] = await q`SELECT GREATEST(
        (SELECT last_number FROM ab_ticket_counters WHERE repo = ${this.repo}),
        COALESCE(MAX(ticket_number), 0))::text AS high FROM ab_tickets WHERE repo = ${this.repo}`
      const high = BigInt(String(rows[0]!.high))
      const chosen = kept === undefined ? high + 1n : BigInt(kept.slice(this.teamKey.length + 1))
      if (chosen > MAX_TICKET_NUMBER) throw new Error('ticket numbers exhausted')
      const clashes: Row[] =
        await q`SELECT id FROM ab_tickets WHERE repo = ${this.repo} AND ticket_number = ${String(chosen)}::bigint`
      if (clashes.length) throw new Error(`requested ticket id already occupied: ${kept}`)
      const number = String(chosen)
      await q`UPDATE ab_ticket_counters SET last_number = ${String(chosen > high ? chosen : high)}::bigint WHERE repo = ${this.repo}`
      const readable = `${this.teamKey}-${number}`
      const id = `ticket-${crypto.randomUUID()}`
      const now = new Date().toISOString()
      const inserted: Row[] = await q`INSERT INTO ab_tickets
        (repo, id, readable_id, ticket_number, creation_key, title, body, state, labels, created_at, updated_at, kind, target_id, issue_links, priority, resolved_at)
        VALUES (${this.repo}, ${id}, ${readable}, ${number}::bigint, ${options.idempotencyKey ?? null}, ${draft.title}, ${draft.body},
          ${state}, ${q.array(draft.labels ?? [], 'text')}, ${now}, ${now}, ${draft.kind ?? 'work'}, ${target},
          ${JSON.stringify(normalizeIssueLinks(draft.issueLinks ?? []))}::jsonb, ${draft.priority ?? 'normal'},
          ${state === this.lifecycle.done ? now : null}::timestamptz)
        ON CONFLICT (repo, creation_key) DO NOTHING RETURNING *, revision::text AS revision`
      let row = inserted[0]
      if (!row && options.idempotencyKey !== undefined) {
        const adopted: Row[] = await q`SELECT *, revision::text AS revision FROM ab_tickets
          WHERE repo = ${this.repo} AND creation_key = ${options.idempotencyKey} FOR UPDATE`
        row = adopted[0]
      }
      if (!row) throw new Error('database ticket create failed')
      if (String(row.id) === id) {
        for (const blocker of [...new Set(blockers)]) {
          if (blocker === id)
            throw new Error(`database ticket source: ticket "${id}" cannot block itself`)
          await q`INSERT INTO ab_ticket_blockers (repo, ticket_id, blocker_id)
            VALUES (${this.repo}, ${id}, ${blocker}) ON CONFLICT DO NOTHING`
        }
      }
      return this.record(q, row)
    })
  }

  async update(id: string, patch: TicketUpdate): Promise<void> {
    await this.mutate(id, { kind: 'update', patch })
  }

  async addBlocker(id: string, blockerId: string): Promise<void> {
    await this.mutate(id, { kind: 'blockers', operation: 'block', ids: [blockerId] })
  }

  async removeBlocker(id: string, blockerId: string): Promise<void> {
    await this.mutate(id, { kind: 'blockers', operation: 'unblock', ids: [blockerId] })
  }

  async mutateIfRevision(id: string, expected: string, mutation: TicketMutation): Promise<void> {
    if (!expected.trim()) throw new Error('expected revision must be nonblank')
    await this.mutate(id, mutation, expected)
  }

  private async mutate(id: string, mutation: TicketMutation, expected?: string): Promise<void> {
    const patch = mutation.kind === 'update' ? validateTicketUpdate(mutation.patch) : undefined
    await this.retry.tx(this.sql, async (q) => {
      if (patch && (patch.kind !== undefined || patch.target !== undefined)) await this.graphLock(q)
      const state = mutation.kind === 'transition' ? await this.state(q, mutation.state) : undefined
      const row = await this.require(q, id, 'mutation', true)
      const storageId = String(row.id)
      const revision = String(row.revision)
      if (expected !== undefined && revision !== expected)
        throw new TicketRevisionConflict(id, expected, revision)
      let changed = false
      if (patch) {
        const target = await this.tree(q, row, patch)
        const kind = patch.kind ?? String(row.kind)
        const title = patch.title ?? String(row.title)
        const body = patch.body ?? String(row.body)
        const labels = patch.labels ?? strings(row.labels)
        const stored = issueLinksOf(row)
        const links = patch.issueLinks ?? stored
        const storedPriority = storedLevel(row.priority) ?? 'normal'
        const priority = patch.priority ?? storedPriority
        changed =
          kind !== row.kind ||
          target !== row.target_id ||
          title !== row.title ||
          body !== row.body ||
          JSON.stringify([...new Set(labels)].sort()) !==
            JSON.stringify([...new Set(strings(row.labels))].sort()) ||
          JSON.stringify(links) !== JSON.stringify(stored) ||
          priority !== storedPriority
        if (changed)
          await q`UPDATE ab_tickets SET kind = ${kind}, target_id = ${target}, title = ${title}, body = ${body}, labels = ${q.array(labels, 'text')}, issue_links = ${JSON.stringify(links)}::jsonb, priority = ${priority} WHERE repo = ${this.repo} AND id = ${storageId}`
      } else if (mutation.kind === 'transition') {
        changed = row.state !== state
        if (changed)
          await q`UPDATE ab_tickets SET state = ${state},
            resolved_at = CASE WHEN ${state}::text = ${this.lifecycle.done}::text THEN ${new Date().toISOString()}::timestamptz ELSE NULL END
            WHERE repo = ${this.repo} AND id = ${storageId}`
      } else if (mutation.kind === 'blockers') {
        const keys = new Set<string>()
        for (const blocker of mutation.ids) {
          const target =
            mutation.operation === 'block' || expected !== undefined
              ? await this.require(q, blocker, 'blocker')
              : await this.lookup(q, blocker)
          if (!target) continue
          const key = String(target.id)
          if (mutation.operation === 'block' && key === storageId)
            throw new Error(`ticket "${id}" cannot block itself`)
          keys.add(key)
        }
        const ids = [...keys]
        for (const blocker of ids) {
          const rows: Row[] =
            mutation.operation === 'block'
              ? await q`INSERT INTO ab_ticket_blockers (repo, ticket_id, blocker_id) VALUES (${this.repo}, ${storageId}, ${blocker}) ON CONFLICT DO NOTHING RETURNING blocker_id`
              : await q`DELETE FROM ab_ticket_blockers WHERE repo = ${this.repo} AND ticket_id = ${storageId} AND blocker_id = ${blocker} RETURNING blocker_id`
          changed ||= rows.length > 0
        }
      }
      if (changed)
        await q`UPDATE ab_tickets SET revision = revision + 1, updated_at = ${new Date().toISOString()} WHERE repo = ${this.repo} AND id = ${storageId}`
    })
  }

  async dependencyStates(ids: string[]): Promise<DependencyState[]> {
    return Promise.all(
      ids.map((id) =>
        // One run per id keeps each id's state read + blockers query
        // sequential on one pinned connection; the ids stay concurrent.
        this.retry.run(this.sql, async (q) => {
          const row = await this.lookup(q, id)
          if (!row) return { id, exists: false, resolved: false, blockedBy: [] }
          return {
            id,
            exists: true,
            resolved: String(row.state) === this.lifecycle.done,
            state: String(row.state),
            blockedBy: await this.blockers(q, String(row.id)),
          }
        }),
      ),
    )
  }
}
