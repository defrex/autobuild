/**
 * Lockstep pin between the drizzle schema (`schema.ts`, the source of truth)
 * and the inline bootstrap DDL (`store.ts`): the declared tables and the
 * DDL-created tables must agree on columns (presence, order, type, nullability,
 * primary-key shape) and indexes (name, columns, uniqueness, partiality), so
 * neither representation can silently drift from the other.
 *
 * The comparison helpers are parameterized on `(table, db)` rather than closing
 * over the real tree: the same code path that checks `schema.ts` against
 * `BOOTSTRAP_DDL` also checks deliberately divergent synthetic fixtures, which
 * is how the negative tests below prove the checks actually bite.
 */
import { Database } from 'bun:sqlite'
import { sql } from 'drizzle-orm'
import { describe, expect, test } from 'bun:test'
import {
  getTableConfig,
  index,
  integer,
  primaryKey,
  sqliteTable,
  text,
  unique,
  uniqueIndex,
  type IndexColumn,
  type SQLiteTable,
} from 'drizzle-orm/sqlite-core'
import {
  operatorPresence,
  scanCadence,
  artifacts,
  builds,
  events,
  openBuilds,
  repoArtifacts,
  repoEvents,
  reducerSnapshots,
  repoStreams,
  repoChangePositions,
  buildChangePositions,
  buildListingFacts,
  buildDispatchFacts,
  buildPublishedShas,
  buildNodeTargets,
  buildPendingAttachments,
  buildPendingRejections,
  nodePollObservations,
  repoWakePositions,
  buildLandingFacts,
  buildLandingTransports,
  repoReadiness,
  repoLandingRevisions,
  sessionArtifacts,
  sessionEvents,
  sessions,
  streamChunks,
  streams,
  ticketAssets,
} from './schema'
import {
  BOOTSTRAP_DDL,
  BUILD_CHANGE_DDL,
  BUILD_LISTING_DDL,
  BUILD_LISTING_MERGE_FACTS_DDL,
} from './store'
import { DISPATCH_FACTS_DDL } from './wake-index'

/** Everything an opened store creates: the bootstrap DDL, then the build
 * change positions, listing facts and wake index the `ensure*` steps install. */
const STORE_DDL = [
  ...BOOTSTRAP_DDL,
  BUILD_CHANGE_DDL,
  BUILD_LISTING_DDL,
  BUILD_LISTING_MERGE_FACTS_DDL,
  DISPATCH_FACTS_DDL,
] as const

const tables: Record<string, SQLiteTable> = {
  builds,
  events,
  artifacts,
  open_builds: openBuilds,
  operator_presence: operatorPresence,
  scan_cadence: scanCadence,
  repo_streams: repoStreams,
  repo_change_positions: repoChangePositions,
  build_change_positions: buildChangePositions,
  build_listing_facts: buildListingFacts,
  build_dispatch_facts: buildDispatchFacts,
  build_published_shas: buildPublishedShas,
  build_node_targets: buildNodeTargets,
  build_pending_attachments: buildPendingAttachments,
  build_pending_rejections: buildPendingRejections,
  node_poll_observations: nodePollObservations,
  repo_wake_positions: repoWakePositions,
  build_landing_facts: buildLandingFacts,
  build_landing_transports: buildLandingTransports,
  repo_readiness: repoReadiness,
  repo_landing_revisions: repoLandingRevisions,
  repo_events: repoEvents,
  repo_artifacts: repoArtifacts,
  ticket_assets: ticketAssets,
  reducer_snapshots: reducerSnapshots,
  sessions,
  session_events: sessionEvents,
  session_artifacts: sessionArtifacts,
  streams,
  stream_chunks: streamChunks,
}

interface DeclaredColumn {
  name: string
  /** `getSQLType()` uppercased — compared case-insensitively against the DDL. */
  type: string
  notNull: boolean
  /** Column-level `primaryKey()` or a composite `primaryKey()` member. */
  pk: boolean
  /** True only for a column-level `.primaryKey()` — the only PK shape under
   * which SQLite reports `notnull = 0` (see the waiver comment on
   * `columnMismatches`). */
  columnLevelPk: boolean
}

interface DdlColumn {
  name: string
  type: string
  notnull: number
  /** 1-based position in the table's primary key, 0 when not part of it. */
  pk: number
}

interface IndexSpec {
  name: string
  /** Column names in index order, comma-joined. */
  columns: string
  unique: boolean
  partial: boolean
}

// ---------------------------------------------------------------- descriptors

/** Columns as the drizzle schema declares them, in declaration order. */
function declaredColumns(table: SQLiteTable): DeclaredColumn[] {
  const config = getTableConfig(table)
  const composite = new Set(config.primaryKeys.flatMap((pk) => pk.columns.map((c) => c.name)))
  return config.columns.map((c) => ({
    name: c.name,
    type: c.getSQLType().toUpperCase(),
    notNull: c.notNull,
    pk: c.primary === true || composite.has(c.name),
    columnLevelPk: c.primary === true,
  }))
}

/** The declared primary-key column sequence: the composite `primaryKey()`
 * config order when one exists, else the column-level `primaryKey()` columns
 * in declaration order. */
function declaredPrimaryKeySequence(table: SQLiteTable, declared: DeclaredColumn[]): string[] {
  const composite = getTableConfig(table).primaryKeys
  if (composite.length > 0) return composite.flatMap((pk) => pk.columns.map((c) => c.name))
  return declared.filter((c) => c.pk).map((c) => c.name)
}

/** Columns as `PRAGMA table_info` reports them for the applied DDL, in DDL
 * order. */
function ddlColumns(db: Database, tableName: string): DdlColumn[] {
  return db.query(`PRAGMA table_info('${tableName}')`).all() as DdlColumn[]
}

/** PRAGMA reports expression slots without names. Their position is checked
 * here; the rewrite-index query-plan assertion also pins its expression. */
function columnName(c: IndexColumn): string {
  if (!('name' in c)) return '<expression>'
  return c.name
}

/** Indexes as the drizzle schema declares them. */
function declaredIndexes(table: SQLiteTable): IndexSpec[] {
  return getTableConfig(table).indexes.map((ix) => ({
    name: ix.config.name,
    columns: ix.config.columns.map(columnName).join(','),
    unique: ix.config.unique,
    partial: ix.config.where !== undefined,
  }))
}

/** Indexes as the applied DDL creates them. PK-backed autoindexes
 * (`origin = 'pk'`) are skipped — they restate the primary key, which the
 * column parity check already pins. UNIQUE-constraint autoindexes
 * (`origin = 'u'`) are excluded too — see the autoindex rationale below. */
function ddlIndexes(db: Database, tableName: string): IndexSpec[] {
  const indexList = db.query(`PRAGMA index_list('${tableName}')`).all() as Array<{
    name: string
    unique: number
    origin: string
    partial: number
  }>
  const out: IndexSpec[] = []
  for (const { name, unique, origin, partial } of indexList) {
    if (origin === 'pk' || origin === 'u') continue
    out.push({
      name,
      columns: (
        db.query(`PRAGMA index_info('${name}')`).all() as Array<{ name: string; seqno: number }>
      )
        .sort((a, b) => a.seqno - b.seqno)
        .map((c) => c.name ?? '<expression>')
        .join(','),
      unique: unique === 1,
      partial: partial === 1,
    })
  }
  return out
}

// ------------------------------------------------------------------ comparison

/**
 * SQLite quirk the not-null rule waives: in a rowid table, a *column-level*
 * `PRIMARY KEY` reports `notnull = 0` even though the primary key of course
 * forbids NULL and drizzle declares such columns `notNull`. Composite
 * table-level PK columns report `notnull = 1` as usual, so the waiver covers
 * *only* column-level PKs (`columnLevelPk`, i.e. the drizzle `.primaryKey()`
 * column builder — the declaration shape under which the quirk occurs): a
 * composite-PK member whose DDL omits `NOT NULL` really does accept NULLs in
 * SQLite and is a divergence, flagged like any other nullability drift.
 *
 * Deliberately not compared: `dflt_value`/defaults (neither side declares
 * any), CHECK constraints, and FK shape — the DDL carries behavior drizzle
 * expresses elsewhere or not at all.
 */
function columnMismatches(declared: DeclaredColumn[], ddl: DdlColumn[]): string[] {
  const mismatches: string[] = []
  const ddlByName = new Map(ddl.map((c) => [c.name, c]))

  const declaredNames = declared.map((c) => c.name)
  const ddlNames = ddl.map((c) => c.name)
  if (declaredNames.join(',') !== ddlNames.join(',')) {
    mismatches.push(`column presence/order: declared [${declaredNames}] vs ddl [${ddlNames}]`)
  }

  for (const c of declared) {
    const d = ddlByName.get(c.name)
    if (!d) continue
    if (c.type !== d.type.toUpperCase()) {
      mismatches.push(`column ${c.name}: declared type ${c.type} vs ddl type ${d.type}`)
    }
    if (d.notnull === 1 && !c.notNull) {
      mismatches.push(`column ${c.name}: ddl NOT NULL but declared nullable`)
    }
    if (d.notnull === 0 && c.notNull && !c.columnLevelPk) {
      mismatches.push(
        `column ${c.name}: declared NOT NULL but ddl nullable (and not a column-level PK)`,
      )
    }
  }

  return mismatches
}

/** PK-sequence comparison, kept separate so it can take the table object. */
function primaryKeyMismatches(table: SQLiteTable, ddl: DdlColumn[]): string[] {
  const declaredSeq = declaredPrimaryKeySequence(table, declaredColumns(table))
  const ddlSeq = ddl
    .filter((c) => c.pk > 0)
    .sort((a, b) => a.pk - b.pk)
    .map((c) => c.name)
  if (declaredSeq.join(',') !== ddlSeq.join(',')) {
    return [`primary key: declared [${declaredSeq}] vs ddl [${ddlSeq}]`]
  }
  return []
}

/** Indexes compared as keyed records keyed by `table/name`; every attribute
 * (columns, unique, partial) must agree. */
function indexMismatches(declared: IndexSpec[], ddl: IndexSpec[]): string[] {
  const mismatches: string[] = []
  const declaredByKey = new Map(declared.map((ix) => [ix.name, ix]))
  const ddlByKey = new Map(ddl.map((ix) => [ix.name, ix]))
  for (const [name, ix] of declaredByKey) {
    const d = ddlByKey.get(name)
    if (!d) {
      mismatches.push(`index ${name}: declared but absent from the ddl`)
      continue
    }
    if (ix.columns !== d.columns) {
      mismatches.push(`index ${name}: declared columns [${ix.columns}] vs ddl [${d.columns}]`)
    }
    if (ix.unique !== d.unique) {
      mismatches.push(`index ${name}: declared unique=${ix.unique} vs ddl unique=${d.unique}`)
    }
    if (ix.partial !== d.partial) {
      mismatches.push(`index ${name}: declared partial=${ix.partial} vs ddl partial=${d.partial}`)
    }
  }
  for (const name of ddlByKey.keys()) {
    if (!declaredByKey.has(name)) mismatches.push(`index ${name}: in the ddl but not declared`)
  }
  return mismatches
}

// ------------------------------------------------------------------- fixtures

/** A `:memory:` database with the given statements applied. */
function memoryDb(ddl: readonly string[]): Database {
  const db = new Database(':memory:')
  for (const statement of ddl) db.exec(statement)
  return db
}

// The real-tree parity assertions below run against `tables` + `BOOTSTRAP_DDL`.
// The fixture tests further down rebuild the same comparison over synthetic
// drizzle tables + synthetic DDL to prove each check fails on a deliberately
// introduced divergence.

describe('schema/DDL parity (real tree)', () => {
  // Guard so a new table can't silently fall out of both parity checks: every
  // table the DDL creates must be present in the test's table map.
  test('every table the DDL creates is covered by the parity check', () => {
    const db = memoryDb(STORE_DDL)
    try {
      const ddlTables = (
        db
          .query("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
          .all() as Array<{
          name: string
        }>
      ).map((t) => t.name)
      expect([...ddlTables].sort()).toEqual(Object.keys(tables).sort())
    } finally {
      db.close()
    }
  })

  test('declared columns match the bootstrap DDL exactly', () => {
    const db = memoryDb(STORE_DDL)
    try {
      for (const [tableName, table] of Object.entries(tables)) {
        const declared = declaredColumns(table)
        const ddl = ddlColumns(db, tableName)
        expect(columnMismatches(declared, ddl).map((m) => `${tableName}: ${m}`)).toEqual([])
        expect(primaryKeyMismatches(table, ddl).map((m) => `${tableName}: ${m}`)).toEqual([])
      }
    } finally {
      db.close()
    }
  })

  test('the not-null waiver applies to column-level PKs only (events.build is a composite member)', () => {
    const eventsCols = declaredColumns(events)
    expect(eventsCols.find((c) => c.name === 'build')).toEqual({
      name: 'build',
      type: 'TEXT',
      notNull: true,
      pk: true,
      columnLevelPk: false,
    })
    const buildsCols = declaredColumns(builds)
    expect(buildsCols.find((c) => c.name === 'slug')).toEqual({
      name: 'slug',
      type: 'TEXT',
      notNull: true,
      pk: true,
      columnLevelPk: true,
    })
  })

  test('declared indexes match the bootstrap DDL exactly (columns, unique, partial)', () => {
    const db = memoryDb(STORE_DDL)
    try {
      for (const [tableName, table] of Object.entries(tables)) {
        expect(
          indexMismatches(declaredIndexes(table), ddlIndexes(db, tableName)).map(
            (m) => `${tableName}: ${m}`,
          ),
        ).toEqual([])
      }
    } finally {
      db.close()
    }
  })

  test('rewrite receipt lookup uses the bounded expression index', () => {
    const db = memoryDb(STORE_DDL)
    try {
      const plan = db
        .query(`EXPLAIN QUERY PLAN SELECT payload FROM events
        WHERE type = 'node.rewritten' AND build = ?
          AND json_extract(payload, '$.previous') = ?
        ORDER BY seq DESC LIMIT 1`)
        .all('node', 'a'.repeat(40))
      expect(JSON.stringify(plan)).toContain('events_node_rewrite_previous')
      expect(JSON.stringify(plan)).not.toContain('SCAN events')
      const cursorPlan = db
        .query(`EXPLAIN QUERY PLAN SELECT payload FROM events
        WHERE type = 'node.rewritten' AND build = ? AND seq < (
          SELECT seq FROM events WHERE type = 'node.rewritten' AND build = ?
          AND json_extract(payload, '$.previous') = ? ORDER BY seq DESC LIMIT 1
        ) ORDER BY seq DESC LIMIT 1`)
        .all('node', 'node', 'a'.repeat(40))
      expect(JSON.stringify(cursorPlan)).toContain('events_node_rewrite_previous')
      expect(JSON.stringify(cursorPlan)).toContain('events_type_build_seq')
      expect(JSON.stringify(cursorPlan)).not.toContain('SCAN events')
    } finally {
      db.close()
    }
  })

  test('the digest-scan index exists on both sides with matching attributes', () => {
    const db = memoryDb(STORE_DDL)
    try {
      const declared = declaredIndexes(events).find((ix) => ix.name === 'events_type_build_seq')
      expect(declared).toEqual({
        name: 'events_type_build_seq',
        columns: 'type,build,seq',
        unique: false,
        partial: false,
      })
      const ddl = ddlIndexes(db, 'events').find((ix) => ix.name === 'events_type_build_seq')
      expect(ddl).toEqual(declared)
    } finally {
      db.close()
    }
  })

  // Autoindex tripwires. `origin = 'u'` autoindexes (`sqlite_autoindex_*`)
  // come from UNIQUE constraints in the DDL, and drizzle table-level
  // `unique()` constraints produce `uniqueConstraints` entries — neither is
  // part of the compared surface above (see `ddlIndexes`). Both are excluded
  // deliberately: autoindex names/order (`sqlite_autoindex_<table>_<N>`) are
  // a SQLite implementation detail and drizzle table-level unique constraints
  // are unnamed in DDL, so any positional mapping would be brittle. Instead
  // of silently ignoring them — which would let a future UNIQUE constraint
  // drift un-pinned — these tripwires turn their appearance into a loud,
  // explained failure that forces the decision to extend the parity surface
  // or re-pin.
  test('no UNIQUE-constraint autoindex exists in the bootstrap DDL (tripwire)', () => {
    const db = memoryDb(STORE_DDL)
    try {
      const offenders: string[] = []
      for (const tableName of Object.keys(tables)) {
        const indexList = db.query(`PRAGMA index_list('${tableName}')`).all() as Array<{
          name: string
          origin: string
        }>
        for (const { name, origin } of indexList) {
          if (origin === 'u') offenders.push(`${tableName}/${name}`)
        }
      }
      expect(
        offenders.length === 0
          ? []
          : [
              `UNIQUE-constraint autoindex(es) ${offenders} found in the DDL — extend the parity surface or re-pin the autoindex exclusion (see the tripwire comment)`,
            ],
      ).toEqual([])
    } finally {
      db.close()
    }
  })

  test('no drizzle table-level unique() constraint is declared (tripwire)', () => {
    const offenders: string[] = []
    for (const [tableName, table] of Object.entries(tables)) {
      const constraints = getTableConfig(table).uniqueConstraints
      if (constraints.length > 0) offenders.push(tableName)
    }
    expect(
      offenders.length === 0
        ? []
        : [
            `table(s) ${offenders} declare drizzle unique() constraints — extend the parity surface or re-pin the autoindex exclusion (see the tripwire comment)`,
          ],
    ).toEqual([])
  })

  // Column-level-unique tripwire. A column-level drizzle `.unique()` surfaces
  // as `column.isUnique` on the built column (drizzle's `uniqueName` defaults
  // to `uniqueKeyName(table, [name])`) but appears in neither
  // `getTableConfig().indexes` nor `uniqueConstraints` — so the compared
  // surface above cannot see it, and a declared-only column-level unique with
  // no matching DDL would pass both index parity and the declared-side
  // tripwire. This test sees the declaration itself (`column.isUnique`); it
  // does NOT see constraint names or DDL-side constraints (the origin-'u'
  // autoindex tripwire above covers the DDL side). Empty today: no real-tree
  // column carries `.unique()`.
  test('no column-level unique() is declared on any column (tripwire)', () => {
    const offenders: string[] = []
    for (const [tableName, table] of Object.entries(tables)) {
      const uniques = getTableConfig(table).columns.filter((c) => c.isUnique === true)
      if (uniques.length > 0)
        offenders.push(`${tableName}(${uniques.map((c) => c.name).join(',')})`)
    }
    expect(
      offenders.length === 0
        ? []
        : [
            `column-level unique() declaration(s) ${offenders} found — extend the parity surface or re-pin (see the column-unique tripwire comment)`,
          ],
    ).toEqual([])
  })
})

// ------------------------------------------------------- negative fixtures
// Each fixture deliberately diverges in exactly one attribute and must be
// flagged by the same helpers that check the real tree. Unique-divergence
// fixtures use `CREATE UNIQUE INDEX` (origin `c`), never a UNIQUE *constraint*,
// so they stay inside the compared surface.

const fixtureTables = {
  mutatedType: {
    table: sqliteTable('fx_type', { a: text('a'), b: integer('b') }),
    ddl: 'CREATE TABLE fx_type (a TEXT, b TEXT)',
  },
  wellFormed: {
    table: sqliteTable('fx_ok', { a: text('a').notNull(), b: integer('b') }),
    ddl: 'CREATE TABLE fx_ok (a TEXT NOT NULL, b INTEGER)',
  },
  missingColumn: {
    table: sqliteTable('fx_missing', { a: text('a'), b: integer('b') }),
    ddl: 'CREATE TABLE fx_missing (a TEXT)',
  },
  notNullDivergence: {
    table: sqliteTable('fx_notnull', { a: text('a') }),
    ddl: 'CREATE TABLE fx_notnull (a TEXT NOT NULL)',
  },
  pkOrder: {
    table: sqliteTable('fx_pk', { a: text('a').notNull(), b: text('b').notNull() }, (t) => [
      primaryKey({ columns: [t.a, t.b] }),
    ]),
    ddl: 'CREATE TABLE fx_pk (a TEXT NOT NULL, b TEXT NOT NULL, PRIMARY KEY (b, a))',
  },
  pkQuirk: {
    // Column-level PK: drizzle says notNull, SQLite reports notnull=0 — the
    // quirk the waiver exists for (column-level PKs only); must NOT be
    // flagged.
    table: sqliteTable('fx_pkq', { id: text('id').primaryKey(), a: text('a') }),
    ddl: 'CREATE TABLE fx_pkq (id TEXT PRIMARY KEY, a TEXT)',
  },
  compositePkNotNullDropped: {
    // A composite-PK member with NOT NULL dropped from the DDL (a stand-in
    // for `events.build`): composite members are NOT covered by the waiver —
    // SQLite really accepts NULLs here — so this must be flagged.
    table: sqliteTable(
      'fx_cpk',
      { build: text('build').notNull(), seq: text('seq').notNull() },
      (t) => [primaryKey({ columns: [t.build, t.seq] })],
    ),
    ddl: 'CREATE TABLE fx_cpk (build TEXT, seq TEXT NOT NULL, PRIMARY KEY (build, seq))',
  },
  compositePkWellFormed: {
    // The control for the fixture above: the same composite PK with NOT NULL
    // kept on both members raises no mismatch.
    table: sqliteTable(
      'fx_cpk2',
      { build: text('build').notNull(), seq: text('seq').notNull() },
      (t) => [primaryKey({ columns: [t.build, t.seq] })],
    ),
    ddl: 'CREATE TABLE fx_cpk2 (build TEXT NOT NULL, seq TEXT NOT NULL, PRIMARY KEY (build, seq))',
  },
  columnUniqueDeclared: {
    // A column-level drizzle `.unique()`: it appears in neither
    // `getTableConfig().indexes` nor `uniqueConstraints`, so the compared
    // surface cannot see it — detected only by the `isUnique` tripwire.
    table: sqliteTable('fx_cu', { a: text('a').unique() }),
    ddl: 'CREATE TABLE fx_cu (a TEXT)',
  },
  declaredUnique: {
    table: sqliteTable('fx_uniq', { a: text('a'), b: text('b') }, (t) => [
      uniqueIndex('fx_uniq_ix').on(t.a, t.b),
    ]),
    ddl: 'CREATE TABLE fx_uniq (a TEXT, b TEXT); CREATE INDEX fx_uniq_ix ON fx_uniq (a, b)',
  },
  ddlUnique: {
    table: sqliteTable('fx_uniq2', { a: text('a'), b: text('b') }, (t) => [
      index('fx_uniq2_ix').on(t.a, t.b),
    ]),
    ddl: 'CREATE TABLE fx_uniq2 (a TEXT, b TEXT); CREATE UNIQUE INDEX fx_uniq2_ix ON fx_uniq2 (a, b)',
  },
  declaredPartial: {
    table: sqliteTable('fx_partial', { a: text('a'), b: integer('b') }, (t) => [
      index('fx_partial_ix').on(t.a).where(sql`${t.b} > 0`),
    ]),
    ddl: 'CREATE TABLE fx_partial (a TEXT, b INTEGER); CREATE INDEX fx_partial_ix ON fx_partial (a)',
  },
  ddlPartial: {
    table: sqliteTable('fx_partial2', { a: text('a'), b: integer('b') }, (t) => [
      index('fx_partial2_ix').on(t.a),
    ]),
    ddl: 'CREATE TABLE fx_partial2 (a TEXT, b INTEGER); CREATE INDEX fx_partial2_ix ON fx_partial2 (a) WHERE b > 0',
  },
  uniqueConstraintDdl: {
    // A UNIQUE *constraint* in the DDL — outside the compared surface; the
    // tripwire detector must fire instead of the parity checks.
    table: sqliteTable('fx_ucon', { a: text('a') }),
    ddl: 'CREATE TABLE fx_ucon (a TEXT UNIQUE)',
  },
  uniqueConstraintDeclared: {
    // A drizzle table-level unique() — the declared-side twin of the tripwire.
    table: sqliteTable('fx_ucon2', { a: text('a') }, (t) => [unique().on(t.a)]),
    ddl: 'CREATE TABLE fx_ucon2 (a TEXT)',
  },
} satisfies Record<string, { table: SQLiteTable; ddl: string }>

describe('schema/DDL parity (divergence fixtures)', () => {
  test('sanity: a well-formed fixture raises no mismatch', () => {
    const f = fixtureTables.wellFormed
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_ok'))).toEqual([])
      expect(primaryKeyMismatches(f.table, ddlColumns(db, 'fx_ok'))).toEqual([])
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_ok'))).toEqual([])
    } finally {
      db.close()
    }
  })

  test('a mutated column type is flagged', () => {
    const f = fixtureTables.mutatedType
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_type'))).toEqual([
        'column b: declared type INTEGER vs ddl type TEXT',
      ])
    } finally {
      db.close()
    }
  })

  test('a column missing on one side is flagged', () => {
    const f = fixtureTables.missingColumn
    const db = memoryDb([f.ddl])
    try {
      const mismatches = columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_missing'))
      expect(mismatches).toHaveLength(1)
      expect(mismatches[0]).toContain('column presence/order')
    } finally {
      db.close()
    }
  })

  test('a not-null divergence on a non-PK column is flagged', () => {
    const f = fixtureTables.notNullDivergence
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_notnull'))).toEqual([
        'column a: ddl NOT NULL but declared nullable',
      ])
    } finally {
      db.close()
    }
  })

  test('a column-level PK with the SQLite notnull=0 quirk is NOT flagged (waiver pin)', () => {
    const f = fixtureTables.pkQuirk
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_pkq'))).toEqual([])
      expect(primaryKeyMismatches(f.table, ddlColumns(db, 'fx_pkq'))).toEqual([])
    } finally {
      db.close()
    }
  })

  test('a primary-key order divergence is flagged', () => {
    const f = fixtureTables.pkOrder
    const db = memoryDb([f.ddl])
    try {
      expect(primaryKeyMismatches(f.table, ddlColumns(db, 'fx_pk'))).toEqual([
        'primary key: declared [a,b] vs ddl [b,a]',
      ])
    } finally {
      db.close()
    }
  })

  test('a declared uniqueIndex over a plain DDL index is flagged', () => {
    const f = fixtureTables.declaredUnique
    const db = memoryDb(f.ddl.split('; '))
    try {
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_uniq'))).toEqual([
        'index fx_uniq_ix: declared unique=true vs ddl unique=false',
      ])
    } finally {
      db.close()
    }
  })

  test('a plain declared index over a unique DDL index is flagged', () => {
    const f = fixtureTables.ddlUnique
    const db = memoryDb(f.ddl.split('; '))
    try {
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_uniq2'))).toEqual([
        'index fx_uniq2_ix: declared unique=false vs ddl unique=true',
      ])
    } finally {
      db.close()
    }
  })

  test('a declared partial index over a plain DDL index is flagged', () => {
    const f = fixtureTables.declaredPartial
    const db = memoryDb(f.ddl.split('; '))
    try {
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_partial'))).toEqual([
        'index fx_partial_ix: declared partial=true vs ddl partial=false',
      ])
    } finally {
      db.close()
    }
  })

  test('a plain declared index over a partial DDL index is flagged', () => {
    const f = fixtureTables.ddlPartial
    const db = memoryDb(f.ddl.split('; '))
    try {
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_partial2'))).toEqual([
        'index fx_partial2_ix: declared partial=false vs ddl partial=true',
      ])
    } finally {
      db.close()
    }
  })

  test('a UNIQUE column constraint trips the DDL-side autoindex tripwire, not the parity checks', () => {
    const f = fixtureTables.uniqueConstraintDdl
    const db = memoryDb([f.ddl])
    try {
      // No divergence in the compared surface itself.
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_ucon'))).toEqual([])
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_ucon'))).toEqual([])
      // The tripwire detector fires: the UNIQUE constraint creates an
      // origin='u' autoindex.
      const indexList = db.query("PRAGMA index_list('fx_ucon')").all() as Array<{ origin: string }>
      expect(indexList.some((ix) => ix.origin === 'u')).toBe(true)
    } finally {
      db.close()
    }
  })

  test('a drizzle table-level unique() constraint trips the declared-side tripwire, not the parity checks', () => {
    const f = fixtureTables.uniqueConstraintDeclared
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_ucon2'))).toEqual([])
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_ucon2'))).toEqual([])
      expect(getTableConfig(f.table).uniqueConstraints.length > 0).toBe(true)
    } finally {
      db.close()
    }
  })

  test('NOT NULL dropped from a composite-PK member is flagged (not waived)', () => {
    const f = fixtureTables.compositePkNotNullDropped
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_cpk'))).toEqual([
        'column build: declared NOT NULL but ddl nullable (and not a column-level PK)',
      ])
    } finally {
      db.close()
    }
  })

  test('control: a composite PK with NOT NULL on both members raises no mismatch', () => {
    const f = fixtureTables.compositePkWellFormed
    const db = memoryDb([f.ddl])
    try {
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_cpk2'))).toEqual([])
      expect(primaryKeyMismatches(f.table, ddlColumns(db, 'fx_cpk2'))).toEqual([])
    } finally {
      db.close()
    }
  })

  test('a column-level unique() is invisible to the compared surface and caught by isUnique', () => {
    const f = fixtureTables.columnUniqueDeclared
    const db = memoryDb([f.ddl])
    try {
      // The compared surface genuinely does not see the constraint — this is
      // the gap the tripwire covers.
      expect(columnMismatches(declaredColumns(f.table), ddlColumns(db, 'fx_cu'))).toEqual([])
      expect(indexMismatches(declaredIndexes(f.table), ddlIndexes(db, 'fx_cu'))).toEqual([])
      // The detection mechanism fires on the built column...
      const column = getTableConfig(f.table).columns[0]
      if (!column) throw new Error('fixture table has no columns')
      expect(column.isUnique).toBe(true)
      // ...and this is the column-level shape, distinct from table-level
      // `unique()` (the uniqueConstraintDeclared fixture), which lands in
      // `uniqueConstraints` instead.
      expect(getTableConfig(f.table).uniqueConstraints.length).toBe(0)
    } finally {
      db.close()
    }
  })
})
