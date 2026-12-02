# Changelog

## Unreleased

## v1.24.0 — 2026-12-02

This release makes Autobuild's web UI easier to find and cheaper to run. Running `ab dispatch --web` now serves the build overview using bounded reads, so polling it costs the same no matter how long the event log grows. The new `ab web status` command shows the URLs of any running web UIs. Janitor visits now record a cost for each operation, which makes their store usage visible.

- [#1490](https://github.com/defrex/autobuild/pull/1490) — Record per-operation costs for janitor visits
- [#1489](https://github.com/defrex/autobuild/pull/1489) — Serve the build overview from ab dispatch --web with bounded reads
- [#1487](https://github.com/defrex/autobuild/pull/1487) — Expose running web UI URLs through ab web status

## v1.23.1 — 2026-12-02

This release fixes how Autobuild recovers when a Vercel snapshot has expired. Recovery now treats an expired snapshot as absent instead of failing on it, so interrupted work can resume.

- [#1484](https://github.com/defrex/autobuild/pull/1484) — Treat expired Vercel snapshots as absent during recovery

## v1.23.0 — 2026-12-02

This release improves how the dispatcher divides its time during bounded passes by reserving part of each pass for admitting new work and intake, so that other processing can't crowd them out. It also restores the conflict recovery assertions that test coverage had lost under bounded admission, which again confirms that held conflict recovery behaves correctly within the new limits.

- [#1479](https://github.com/defrex/autobuild/pull/1479) — Restore conflict recovery assertions under bounded admission
- [#1477](https://github.com/defrex/autobuild/pull/1477) — Reserve bounded-pass time for admission and intake

## v1.22.0 — 2026-12-02

This release is a small reliability fix for Autobuild's conflict-reconciliation epilogue. Conflict runners for held nodes now recover correctly when their start was deferred, so those builds no longer get stuck. Builds that hit a merge conflict while held should keep moving toward merge without anyone stepping in.

- [#1476](https://github.com/defrex/autobuild/pull/1476) — Recover held node conflict runners after deferred starts

## v1.21.0 — 2026-12-02

This release fixes a scheduling problem in the dispatcher that could leave parked leaf work waiting indefinitely. Bounded dispatcher passes now make sure parked leaves still get their turn, so no work stalls behind other activity.

- [#1469](https://github.com/defrex/autobuild/pull/1469) — Prevent parked leaf starvation in bounded dispatcher passes

## v1.20.0 — 2026-12-02

This release makes automated builds safer and more reliable around shutdowns and cleanup. Agents can now stop only processes that their own session started, so they can no longer interrupt work they don't own. Merged builds are fully completed before their workspaces are released. Verify attempts are now kept when an orderly stop interrupts running checks.

- [#1468](https://github.com/defrex/autobuild/pull/1468) — Restrict agents to stopping processes their own session started
- [#1467](https://github.com/defrex/autobuild/pull/1467) — Complete merged builds before releasing their workspaces
- [#1463](https://github.com/defrex/autobuild/pull/1463) — Preserve verify attempts when orderly stops interrupt checks

## v1.19.0 — 2026-12-02

This release makes landing builds more reliable: verify sessions that have already finished are now settled first, so they no longer block a build from landing. It also cuts the temporary storage used by the hot-upgrade integration test fixtures, which makes the test suite lighter to run.

- [#1462](https://github.com/defrex/autobuild/pull/1462) — Reduce hot-upgrade integration fixture temp usage
- [#1461](https://github.com/defrex/autobuild/pull/1461) — Settle finished verify sessions before they block landing

## v1.18.0 — 2026-12-02

This release makes completed tickets queryable and returns them in a more compact form in tickets.list. Hosted ticket preparations now carry over across invocation deadlines instead of being cut short. Relaunching an existing workspace now repairs any missing runtimes. Repository typechecks get more heap headroom, and successor observation tests get more generous timeouts, which makes them more reliable.

- [#1457](https://github.com/defrex/autobuild/pull/1457) — Repair missing runtimes when relaunching existing workspaces
- [#1456](https://github.com/defrex/autobuild/pull/1456) — Give successor observation tests timeout headroom
- [#1454](https://github.com/defrex/autobuild/pull/1454) — Give repository typechecks more heap headroom
- [#1450](https://github.com/defrex/autobuild/pull/1450) — Carry hosted ticket preparations across invocation deadlines
- [#1436](https://github.com/defrex/autobuild/pull/1436) — Make completed tickets queryable and compact in tickets.list

## v1.17.0 — 2026-12-02

This release makes builds more reliable: they now recover when setup leaves tracked files dirty, and sandbox provisioning is time-bounded and keeps its failure diagnostics. A harvest launched by the dispatcher can no longer take ownership of the repository lease. Hosted store requests are now attributed to the callers that made them. A new merged-build listing returns a limited number of results, and the descriptions of MCP repository arguments are clearer.

- [#1451](https://github.com/defrex/autobuild/pull/1451) — Recover builds from tracked files dirtied by setup
- [#1445](https://github.com/defrex/autobuild/pull/1445) — Attribute hosted store requests to their callers
- [#1438](https://github.com/defrex/autobuild/pull/1438) — Bound sandbox provisioning and preserve failure diagnostics
- [#1437](https://github.com/defrex/autobuild/pull/1437) — Prevent dispatcher-launched harvest from owning the repository lease
- [#1433](https://github.com/defrex/autobuild/pull/1433) — Add bounded merged-build listing and clarify MCP repo arguments

## v1.16.0 — 2026-12-02

This release makes hosted operation more reliable in two places. Builds whose start was deferred now carry into the next hosted dispatcher pass, so they are no longer dropped. Vercel sandbox provisioning that was abandoned partway through now resumes from its cloned base instead of starting over.

- [#1432](https://github.com/defrex/autobuild/pull/1432) — Carry deferred starts into the next hosted dispatcher pass
- [#1425](https://github.com/defrex/autobuild/pull/1425) — Resume abandoned Vercel sandbox provisioning at its cloned base

## v1.15.0 — 2026-12-01

This release makes hosted operation more reliable by keeping background janitor work from starving the hosted sweep and intake processes. Routine maintenance can no longer hold up the core work of picking up and advancing builds, so hosted projects should keep moving even while cleanup tasks run.

- [#1417](https://github.com/defrex/autobuild/pull/1417) — Prevent janitor work from starving hosted sweep and intake

## v1.14.0 — 2026-12-01

This release makes hosted builds and operator oversight more reliable. Deadline deferrals can no longer starve hosted builds. Escalations that an abort has made obsolete now close automatically. Every operator status update also keeps outstanding human requests visible.

- [#1407](https://github.com/defrex/autobuild/pull/1407) — Prevent deadline deferrals from starving hosted builds
- [#1403](https://github.com/defrex/autobuild/pull/1403) — Close escalations made obsolete by an abort
- [#1402](https://github.com/defrex/autobuild/pull/1402) — Keep human requests visible in every operator status update

## v1.13.0 — 2026-12-01

This release makes operator attention more accurate and hosted execution more reliable. Tickets now carry four priority levels from every source, and free slots are admitted in that priority order. Operator surfaces now show completed builds that still have open escalations, and they no longer flag routine restack conflicts, unchanged landing captures, or dropped empty commits. Hosted runs now retry transient failures, enforce dispatcher budgets with headroom for teardown, recover completed work from stopped Vercel sandboxes, and cap shared Postgres pools so a saturated pool returns a 503.

- [#1395](https://github.com/defrex/autobuild/pull/1395) — Show completed builds with open escalations across operator surfaces
- [#1394](https://github.com/defrex/autobuild/pull/1394) — Admit free slots in four priority levels
- [#1393](https://github.com/defrex/autobuild/pull/1393) — Prevent false escalations for unchanged landing captures
- [#1392](https://github.com/defrex/autobuild/pull/1392) — Preserve released-client reducer compatibility and stop invalid polls
- [#1386](https://github.com/defrex/autobuild/pull/1386) — Exclude routine restack conflicts from default operator attention
- [#1384](https://github.com/defrex/autobuild/pull/1384) — Acknowledge non-running leaf aborts without reprovisioning
- [#1383](https://github.com/defrex/autobuild/pull/1383) — Recover completed work from stopped Vercel sandboxes
- [#1381](https://github.com/defrex/autobuild/pull/1381) — Re-verify opted-in checks after clean root-targeting restacks
- [#1380](https://github.com/defrex/autobuild/pull/1380) — Enforce hosted dispatcher budgets with teardown headroom
- [#1379](https://github.com/defrex/autobuild/pull/1379) — Retry transient hosted failures without abnormal dispatcher stops
- [#1378](https://github.com/defrex/autobuild/pull/1378) — Accept dropped empty commits and acknowledge completed-build escalations
- [#1373](https://github.com/defrex/autobuild/pull/1373) — Add four ticket priority levels across every source
- [#1371](https://github.com/defrex/autobuild/pull/1371) — Bound shared Postgres pools and return 503 on saturation
- [#1370](https://github.com/defrex/autobuild/pull/1370) — Retire settled watch cursors and remove per-poll seed reads

## v1.12.0 — 2026-11-30

This release makes build slot ownership durable: leaf and node builds keep their slots across waits and runner restarts, and they hold them while runner work continues. Status surfaces now report each build's slot state, with status words and colors that show who owns the slot. Dispatcher boot and hot upgrades are faster because independent runtime preparation stages and filesystem work overlap, packaging and compression work less, and only production dependencies are installed. The launcher and dispatcher also notice prepared upgrade targets, yields and predecessor releases more promptly, and several tests are now more deterministic and finer-grained.

- [#1350](https://github.com/defrex/autobuild/pull/1350) — Keep build slots held while runner work continues
- [#1349](https://github.com/defrex/autobuild/pull/1349) — Make status words and colors reflect build slot ownership
- [#1347](https://github.com/defrex/autobuild/pull/1347) — Make node slot admission durable across waits and runner restarts
- [#1346](https://github.com/defrex/autobuild/pull/1346) — Report each build’s slot state across status surfaces
- [#1343](https://github.com/defrex/autobuild/pull/1343) — Make leaf slot ownership durable across waits and runner restarts
- [#1336](https://github.com/defrex/autobuild/pull/1336) — Make fake sandbox setup cancellation deterministic
- [#1335](https://github.com/defrex/autobuild/pull/1335) — Initialize only required store capabilities in generation readers
- [#1333](https://github.com/defrex/autobuild/pull/1333) — Install only production dependencies when preparing source upgrades
- [#1330](https://github.com/defrex/autobuild/pull/1330) — Split upgrade read-budget coverage into smaller unit tests
- [#1323](https://github.com/defrex/autobuild/pull/1323) — Reuse the private dependency snapshot across runtime import probes
- [#1320](https://github.com/defrex/autobuild/pull/1320) — Observe durable predecessor release promptly in successor preflight
- [#1318](https://github.com/defrex/autobuild/pull/1318) — Overlap independent runtime preparation stages
- [#1316](https://github.com/defrex/autobuild/pull/1316) — Stage distribution packaging files with bounded concurrency
- [#1314](https://github.com/defrex/autobuild/pull/1314) — Observe prepared upgrade targets promptly in the launcher
- [#1303](https://github.com/defrex/autobuild/pull/1303) — Reduce archive compression effort during dispatcher boot
- [#1302](https://github.com/defrex/autobuild/pull/1302) — Observe durable upgrade yield promptly between dispatch ticks
- [#1301](https://github.com/defrex/autobuild/pull/1301) — Overlap independent filesystem work during runtime preparation

## v1.11.1 — 2026-11-25

This release makes the dashboards more informative and more reliable. Repository status now reports the authoritative dispatcher run, so the run it shows is the one actually in charge. Every dashboard now shows the queue depth from the latest ticket scan, giving a consistent view of pending work. The terminal dashboard also keeps the web UI URL on screen so it's always easy to find.

- [#1287](https://github.com/defrex/autobuild/pull/1287) — Report the authoritative dispatcher run in repository status
- [#1286](https://github.com/defrex/autobuild/pull/1286) — Keep the web UI URL visible on the terminal dashboard
- [#1285](https://github.com/defrex/autobuild/pull/1285) — Show the latest ticket scan's queue depth in every dashboard

## v1.11.0 — 2026-11-25

This release makes Autobuild easier to watch and control: a new web UI, served by `ab web` and `ab dispatch --web`, adds live dispatcher overview and build pages, build timelines and step-duration analytics. Hosted projects get much broader MCP support, including repository-scoped connectors, repository agent context served natively, sandbox tools from the hosted endpoint, and native ticket search across GitHub, Linear and hosted tickets for spotting duplicates. Operators now get sandboxes on by default with an explicit lifecycle, an attention digest tool, and a durable build roster with paged, filterable listings. Reliability fixes stop fresh builds from adopting stale branches, recover stranded or incompletely captured builds, and isolate local worktrees, while a large test audit cut integration-test cost without losing regression coverage.

- [#1277](https://github.com/defrex/autobuild/pull/1277) — Serve repository agent context natively over MCP
- [#1276](https://github.com/defrex/autobuild/pull/1276) — Recover leaf builds stranded by rewritten targets
- [#1275](https://github.com/defrex/autobuild/pull/1275) — Run Vercel operator provisioning in a detached guest command
- [#1273](https://github.com/defrex/autobuild/pull/1273) — Align build details and phone escalation sign-offs
- [#1272](https://github.com/defrex/autobuild/pull/1272) — Restore the ghost Copy as Markdown style on docs pages
- [#1269](https://github.com/defrex/autobuild/pull/1269) — Prevent fresh builds from adopting stale local branches
- [#1268](https://github.com/defrex/autobuild/pull/1268) — Record missing corpus shapes for web analytics reducers
- [#1266](https://github.com/defrex/autobuild/pull/1266) — Enable hosted operator sandboxes by default
- [#1263](https://github.com/defrex/autobuild/pull/1263) — Add build timelines and step-duration analytics
- [#1262](https://github.com/defrex/autobuild/pull/1262) — Add native GitHub ticket search
- [#1260](https://github.com/defrex/autobuild/pull/1260) — Exit 131 after a graceful dispatcher SIGQUIT drain
- [#1259](https://github.com/defrex/autobuild/pull/1259) — Add team-scoped Linear ticket search
- [#1258](https://github.com/defrex/autobuild/pull/1258) — Add an operator attention digest tool
- [#1256](https://github.com/defrex/autobuild/pull/1256) — Add repository-scoped MCP connectors to hosted projects
- [#1255](https://github.com/defrex/autobuild/pull/1255) — Search hosted tickets through the remote ticket protocol
- [#1254](https://github.com/defrex/autobuild/pull/1254) — Bound operator reads with a transactional open-build index
- [#1253](https://github.com/defrex/autobuild/pull/1253) — Add an explicit operator sandbox lifecycle
- [#1248](https://github.com/defrex/autobuild/pull/1248) — Capture each repository's agent context into the store
- [#1242](https://github.com/defrex/autobuild/pull/1242) — Serve sandbox tools from the hosted MCP endpoint
- [#1241](https://github.com/defrex/autobuild/pull/1241) — Add ticket search for duplicate detection through CLI and MCP
- [#1240](https://github.com/defrex/autobuild/pull/1240) — Add ticket asset tools for remote ticket authors
- [#1239](https://github.com/defrex/autobuild/pull/1239) — Filter paged build listings by kind, outcome and recent activity
- [#1218](https://github.com/defrex/autobuild/pull/1218) — Add visual and layout-shift evidence for the web UI
- [#1217](https://github.com/defrex/autobuild/pull/1217) — Stop MCP unit tests leaking the SSE keep-alive timer
- [#1214](https://github.com/defrex/autobuild/pull/1214) — Add live dispatcher overview and build pages
- [#1213](https://github.com/defrex/autobuild/pull/1213) — Build web overview frames from the roster and change feed
- [#1204](https://github.com/defrex/autobuild/pull/1204) — Share dashboard vocabulary across terminal and web protocols
- [#1203](https://github.com/defrex/autobuild/pull/1203) — Break the reducer-registry and build-runner import cycle
- [#1202](https://github.com/defrex/autobuild/pull/1202) — Make pinned verify Bun available beside its resolved executable
- [#1198](https://github.com/defrex/autobuild/pull/1198) — Detect incomplete landing captures and recover safely
- [#1197](https://github.com/defrex/autobuild/pull/1197) — Consolidate optimization, ticket and forge scenario tests
- [#1196](https://github.com/defrex/autobuild/pull/1196) — Add a durable build roster with bounded finished history
- [#1195](https://github.com/defrex/autobuild/pull/1195) — Consolidate ticket tests and move in-memory cases to unit coverage
- [#1192](https://github.com/defrex/autobuild/pull/1192) — Reduce tooling integration test cost while preserving coverage
- [#1191](https://github.com/defrex/autobuild/pull/1191) — Audit hosted-dispatcher and sandbox integration tests
- [#1190](https://github.com/defrex/autobuild/pull/1190) — Audit release and publish tooling tests for regression value
- [#1186](https://github.com/defrex/autobuild/pull/1186) — Reduce hosted service integration test duplication
- [#1185](https://github.com/defrex/autobuild/pull/1185) — Audit PostgreSQL integration tests for regression value
- [#1184](https://github.com/defrex/autobuild/pull/1184) — Audit config, plugin and SDK tests for regression value
- [#1183](https://github.com/defrex/autobuild/pull/1183) — Consolidate store and operator tests at cheaper seams
- [#1182](https://github.com/defrex/autobuild/pull/1182) — Consolidate kernel integration tests at cheaper regression seams
- [#1181](https://github.com/defrex/autobuild/pull/1181) — Consolidate runner and account tests at cheaper regression seams
- [#1180](https://github.com/defrex/autobuild/pull/1180) — Consolidate forge port regression tests
- [#1179](https://github.com/defrex/autobuild/pull/1179) — Consolidate dispatcher runtime regression tests
- [#1178](https://github.com/defrex/autobuild/pull/1178) — Audit integration-node scenarios for regression value
- [#1177](https://github.com/defrex/autobuild/pull/1177) — Add a local dispatcher ownership preference
- [#1176](https://github.com/defrex/autobuild/pull/1176) — Trim redundant ticket and harvest CLI integration coverage
- [#1175](https://github.com/defrex/autobuild/pull/1175) — Prune redundant installation integration tests
- [#1174](https://github.com/defrex/autobuild/pull/1174) — Prune CLI plumbing integration tests while preserving coverage
- [#1173](https://github.com/defrex/autobuild/pull/1173) — Audit harvest and process tests while preserving regression coverage
- [#1172](https://github.com/defrex/autobuild/pull/1172) — Prune terminal and build-control integration tests
- [#1171](https://github.com/defrex/autobuild/pull/1171) — Move pure status and repository-read tests to guarded unit coverage
- [#1170](https://github.com/defrex/autobuild/pull/1170) — Consolidate redundant dispatcher recovery integration tests
- [#1169](https://github.com/defrex/autobuild/pull/1169) — Audit build-runner integration tests for regression value
- [#1168](https://github.com/defrex/autobuild/pull/1168) — Serve the web UI from ab dispatch --web
- [#1163](https://github.com/defrex/autobuild/pull/1163) — Audit dispatcher scoping integration tests for regression value
- [#1162](https://github.com/defrex/autobuild/pull/1162) — Isolate local build worktrees from checkout dependencies
- [#1161](https://github.com/defrex/autobuild/pull/1161) — Refresh workspace dependencies after restacks change the base
- [#1160](https://github.com/defrex/autobuild/pull/1160) — Budget optimization work in active hours and inherit node priority
- [#1159](https://github.com/defrex/autobuild/pull/1159) — Slim hosted-service regression tests and move pure cases to unit tests
- [#1155](https://github.com/defrex/autobuild/pull/1155) — Consolidate workspace port regression tests
- [#1148](https://github.com/defrex/autobuild/pull/1148) — Prune redundant pipeline-core scenario tests
- [#1142](https://github.com/defrex/autobuild/pull/1142) — Add derived reducers and build duration rollups
- [#1141](https://github.com/defrex/autobuild/pull/1141) — Consolidate dispatch and dashboard tests for regression value
- [#1128](https://github.com/defrex/autobuild/pull/1128) — Prune redundant watch and wait CLI integration tests
- [#1124](https://github.com/defrex/autobuild/pull/1124) — Audit dispatcher part A tests for regression value
- [#1118](https://github.com/defrex/autobuild/pull/1118) — Prevent GitHub blocker races during ticket creation and claim
- [#1105](https://github.com/defrex/autobuild/pull/1105) — Add a read-only repository web server with ab web
- [#1104](https://github.com/defrex/autobuild/pull/1104) — Speed up slow integration tests while preserving regression coverage
- [#1103](https://github.com/defrex/autobuild/pull/1103) — Add allowlisted checkout-local configuration overrides
- [#1101](https://github.com/defrex/autobuild/pull/1101) — Add an ordered changed-builds feed and paged build listing
- [#1089](https://github.com/defrex/autobuild/pull/1089) — Guide agents to keep only regression-worthy tests

## v1.10.0 — 2026-11-23

This release introduces optimization nodes, which let Autobuild pursue measurable objectives using paired, pinned measurement harnesses, durable pairwise judge panels, a proposer phase and objective progress shown on the dashboard and in status. Dispatcher intake gains open-PR backpressure, honors urgent priority, and lets operators start a single ticket while intake is paused, alongside a new built-in Antigravity runtime backed by the agy CLI. Settled leaf builds can now be reopened with feedback on their existing PRs, failing forge CI on finished leaves is flagged for attention, and GitHub rate limits are handled by exposing quota and pausing polling safely. Startup is faster because commands and runtimes load only when first used, and many reliability fixes keep work and history intact when Git refuses archive ref pushes.

- [#1067](https://github.com/defrex/autobuild/pull/1067) — Apply configured creation labels to tickets Autobuild files
- [#1066](https://github.com/defrex/autobuild/pull/1066) — Preserve workspace and node history when archive refs are refused
- [#1062](https://github.com/defrex/autobuild/pull/1062) — Keep leaf rewrites moving when archive refs are refused
- [#1061](https://github.com/defrex/autobuild/pull/1061) — Enter GitHub cooldown on successful exhausted responses
- [#1060](https://github.com/defrex/autobuild/pull/1060) — Refuse removed reducer revisions and lowered versions
- [#1059](https://github.com/defrex/autobuild/pull/1059) — Isolate app-load Chromium scratch from package verification
- [#1058](https://github.com/defrex/autobuild/pull/1058) — Make panel PATH fixtures independent of the runner environment
- [#1057](https://github.com/defrex/autobuild/pull/1057) — Run terminal visual verification when capture helpers change
- [#1052](https://github.com/defrex/autobuild/pull/1052) — Isolate Git fixtures and support Arch dynamic loader output
- [#1029](https://github.com/defrex/autobuild/pull/1029) — Allow operators to start one ticket while intake is paused
- [#1028](https://github.com/defrex/autobuild/pull/1028) — Add built-in Antigravity runtime backed by the agy CLI
- [#1027](https://github.com/defrex/autobuild/pull/1027) — Allow interactive operators to fast-forward main safely
- [#1026](https://github.com/defrex/autobuild/pull/1026) — Add open-PR backpressure to dispatcher intake
- [#1025](https://github.com/defrex/autobuild/pull/1025) — Use active builds for operator startup and timeout reconciliation
- [#1024](https://github.com/defrex/autobuild/pull/1024) — Honor urgent priority across parked work and new claims
- [#1023](https://github.com/defrex/autobuild/pull/1023) — Reopen settled leaf builds with feedback on their existing PRs
- [#1022](https://github.com/defrex/autobuild/pull/1022) — Surface failing forge CI as attention on finished leaves
- [#1021](https://github.com/defrex/autobuild/pull/1021) — Expose GitHub quota and pause polling safely on rate limits
- [#1020](https://github.com/defrex/autobuild/pull/1020) — Defer dispatcher and provider runtime loading until first use
- [#1018](https://github.com/defrex/autobuild/pull/1018) — Add optional hold reasons across status surfaces
- [#1017](https://github.com/defrex/autobuild/pull/1017) — Stop node verification after landing and skip empty ranges
- [#1016](https://github.com/defrex/autobuild/pull/1016) — Load command implementations only when their command executes
- [#1015](https://github.com/defrex/autobuild/pull/1015) — Allow verified hand-pushed commits when landing nodes
- [#1014](https://github.com/defrex/autobuild/pull/1014) — Let optimization attempts read objectives in scoped sessions
- [#1003](https://github.com/defrex/autobuild/pull/1003) — Give command verify steps the verify base
- [#1002](https://github.com/defrex/autobuild/pull/1002) — Resolve generated-file restack conflicts by regeneration
- [#1001](https://github.com/defrex/autobuild/pull/1001) — Combine independent reducer changes without version conflicts
- [#1000](https://github.com/defrex/autobuild/pull/1000) — Pin buildReadFacts at its computed version of 114
- [#999](https://github.com/defrex/autobuild/pull/999) — Correct optimization settlement documentation
- [#998](https://github.com/defrex/autobuild/pull/998) — Stop the measurement test from starting a real-clock heartbeat
- [#997](https://github.com/defrex/autobuild/pull/997) — Resume teardown-abandoned provisioning within dispatcher budgets
- [#996](https://github.com/defrex/autobuild/pull/996) — Recover integration nodes from flagged stale workspaces
- [#994](https://github.com/defrex/autobuild/pull/994) — Prove optimization nodes end to end and publish adopter guidance
- [#993](https://github.com/defrex/autobuild/pull/993) — Classify clean dispatcher Ctrl-C exits as operator stops
- [#992](https://github.com/defrex/autobuild/pull/992) — Prevent app-load settling from starving on busy hosts
- [#991](https://github.com/defrex/autobuild/pull/991) — Make the launcher Ctrl-Z PTY test wait for job-control states
- [#990](https://github.com/defrex/autobuild/pull/990) — Skip landing measurements whose baseline is already superseded
- [#989](https://github.com/defrex/autobuild/pull/989) — Isolate judge storage and make preference writes atomic
- [#988](https://github.com/defrex/autobuild/pull/988) — Add judge session evidence decoding and dashboard attribution; retain isolated primary-only judge execution pending reviewed alternate support
- [#987](https://github.com/defrex/autobuild/pull/987) — Measure panel noise and progress for optimization nodes
- [#986](https://github.com/defrex/autobuild/pull/986) — Accept optimization attempts using judge-panel win rates
- [#985](https://github.com/defrex/autobuild/pull/985) — Settle unmeasured merges and clean up settled attempt branches
- [#984](https://github.com/defrex/autobuild/pull/984) — Capture optimization objective progress in terminal verification
- [#983](https://github.com/defrex/autobuild/pull/983) — Preserve CLI watch delivery across discovery and cursor resume
- [#982](https://github.com/defrex/autobuild/pull/982) — Record the checked-out commit as the workspace contribution base
- [#981](https://github.com/defrex/autobuild/pull/981) — Reverify waiting builds after a clean resume restack
- [#980](https://github.com/defrex/autobuild/pull/980) — Make context manifests accurately advertise ticket waits
- [#979](https://github.com/defrex/autobuild/pull/979) — Keep wait-only escalations from waking attention monitors
- [#978](https://github.com/defrex/autobuild/pull/978) — Preserve candidate recovery when Git refuses archive ref pushes
- [#977](https://github.com/defrex/autobuild/pull/977) — Keep prospective node landing policy consistent after path misses
- [#976](https://github.com/defrex/autobuild/pull/976) — Diagnose deprecated and unconsumed profile role entries
- [#975](https://github.com/defrex/autobuild/pull/975) — Preserve janitor backoff for inert leaf resume commands
- [#974](https://github.com/defrex/autobuild/pull/974) — Project stream seeds onto released client contracts
- [#973](https://github.com/defrex/autobuild/pull/973) — Give the remote hosted ticket client native paging
- [#972](https://github.com/defrex/autobuild/pull/972) — Add the optimization node proposer phase
- [#971](https://github.com/defrex/autobuild/pull/971) — Delegate node runner credentials by build slug in Vercel Sandbox
- [#970](https://github.com/defrex/autobuild/pull/970) — Add durable pairwise judge panels for panel objectives
- [#968](https://github.com/defrex/autobuild/pull/968) — Gate optimization-node landing on fresh measurements
- [#967](https://github.com/defrex/autobuild/pull/967) — Measure optimization objectives with paired, pinned harnesses
- [#966](https://github.com/defrex/autobuild/pull/966) — Show optimization objective progress across dashboard and status
- [#965](https://github.com/defrex/autobuild/pull/965) — Stop optimization nodes and gate their completion
- [#964](https://github.com/defrex/autobuild/pull/964) — Give optimization attempts context, harness protection, and declining
- [#962](https://github.com/defrex/autobuild/pull/962) — Define optimization node objectives and their event contract

## v1.9.0 — 2026-11-18

This release makes landing gated pull requests more resilient: it uses GitHub's REST API for landing reads and can still land PRs when GitHub GraphQL is unavailable. It also falls back to REST when git refuses to push archive refs. Configured event hooks can now be delivered to local commands and to signed HTTPS webhooks. Web app problems are easier to catch, because browser errors now go to the runtime logs and verify fails if the app crashes while loading.

- [#961](https://github.com/defrex/autobuild/pull/961) — Land gated PRs when GitHub GraphQL is unavailable
- [#960](https://github.com/defrex/autobuild/pull/960) — Use REST for GitHub landing reads
- [#959](https://github.com/defrex/autobuild/pull/959) — Deliver hooks to signed HTTPS webhooks
- [#958](https://github.com/defrex/autobuild/pull/958) — Fall back to REST when git refuses archive ref pushes
- [#957](https://github.com/defrex/autobuild/pull/957) — Deliver configured event hooks to local commands
- [#956](https://github.com/defrex/autobuild/pull/956) — Fail verify when the web app crashes while loading
- [#955](https://github.com/defrex/autobuild/pull/955) — Report browser errors from the web app to runtime logs

## v1.8.1 — 2026-11-17

This patch release fixes a regression from #951 that made the web dashboard and settings pages crash in the browser with a "Bun is not defined" error. Both pages load normally again.

- Fix the web dashboard and settings pages crashing in the browser with "Bun is not defined", a regression from [#951](https://github.com/defrex/autobuild/pull/951)

## v1.8.0 — 2026-11-17

This release makes builds that depend on other tickets much smoother. Waiting builds now park without holding capacity, are restacked before their declaring phase resumes, and are released automatically when their blockers complete, and these waits now appear across status surfaces and watch streams. Merge safety is also tighter: consent is bound to the exact head the operator reviewed, merge rules match the paths a change actually touches, and consent is revoked when a reconcile edits protected files. Every ready leaf now gets a landing decision, and abort can return tickets to ready while reporting completed hand-backs.

- [#954](https://github.com/defrex/autobuild/pull/954) — Release waiting builds automatically when their blockers complete
- [#953](https://github.com/defrex/autobuild/pull/953) — Revoke merge consent when reconciles edit protected files
- [#952](https://github.com/defrex/autobuild/pull/952) — Show build waits across status surfaces and watch streams
- [#951](https://github.com/defrex/autobuild/pull/951) — Restack waiting builds before resuming their declaring phase
- [#950](https://github.com/defrex/autobuild/pull/950) — Match merge rules on the paths a change touches
- [#949](https://github.com/defrex/autobuild/pull/949) — Park builds waiting on tickets without holding capacity
- [#948](https://github.com/defrex/autobuild/pull/948) — Record the paths each candidate head changes
- [#947](https://github.com/defrex/autobuild/pull/947) — Let abort return tickets to ready and report completed hand-backs
- [#946](https://github.com/defrex/autobuild/pull/946) — Bind merge consent to the head the operator reviewed
- [#945](https://github.com/defrex/autobuild/pull/945) — Give every ready leaf a landing decision

## v1.7.0 — 2026-11-13

This release adds label-selected role profiles, letting individual tickets choose how they are executed. GitHub ticket handling is tighter throughout: tickets are now assigned at creation with assignees exposed, ready issues lacking an assignee are reported, rate limits are isolated by credential scope, and newest-ticket paging is defined as newest filed first. Reliability improves as well, with hosted ticket preparations recovering after lost creation responses, scenario dispatch leases staying valid across stepping-clock passes, and feed checkpoints no longer carrying redundant dashboard history. The account-menu disclosure also now renders with a supported packaged font.

- [#938](https://github.com/defrex/autobuild/pull/938) — Add label-selected role profiles for per-ticket execution
- [#937](https://github.com/defrex/autobuild/pull/937) — Assign GitHub tickets at creation and expose assignees
- [#936](https://github.com/defrex/autobuild/pull/936) — Report ready GitHub issues that have no assignee
- [#933](https://github.com/defrex/autobuild/pull/933) — Isolate GitHub rate limits by credential scope
- [#932](https://github.com/defrex/autobuild/pull/932) — Define newest ticket paging as newest filed first
- [#931](https://github.com/defrex/autobuild/pull/931) — Keep scenario dispatch leases valid across stepping-clock passes
- [#930](https://github.com/defrex/autobuild/pull/930) — Render the account-menu disclosure with a supported packaged font
- [#929](https://github.com/defrex/autobuild/pull/929) — Recover hosted ticket preparations after lost creation responses
- [#928](https://github.com/defrex/autobuild/pull/928) — Remove redundant dashboard history from feed checkpoints

## v1.6.0 — 2026-11-11

This release focuses on keeping dispatch resilient and capacity available: finished builds waiting for merge no longer hold capacity, stalled dispatchers keep running when their lease remains unclaimed, and prolonged janitor failures now escalate while recovery continues. Local worktrees can be restored from remote archive refs, hosted harvest authority is preserved across dispatch invocations, and checkout-mode dispatch now starts with the GitHub ticket source. Operators also get clearer signals, with abandoned ticket preparations surfaced in default watch attention and the durable effects of merge readiness refusals clarified, alongside more reliable node integration scenarios under load.

- [#927](https://github.com/defrex/autobuild/pull/927) — Keep node integration scenarios reliable under load
- [#926](https://github.com/defrex/autobuild/pull/926) — Start checkout-mode dispatch with the GitHub ticket source
- [#925](https://github.com/defrex/autobuild/pull/925) — Preserve hosted harvest authority across dispatch invocations
- [#924](https://github.com/defrex/autobuild/pull/924) — Surface abandoned ticket preparations in default watch attention
- [#922](https://github.com/defrex/autobuild/pull/922) — Clarify durable effects of merge readiness refusals
- [#921](https://github.com/defrex/autobuild/pull/921) — Keep stalled dispatchers running when their lease remains unclaimed
- [#920](https://github.com/defrex/autobuild/pull/920) — Escalate prolonged janitor failures while continuing recovery
- [#919](https://github.com/defrex/autobuild/pull/919) — Free capacity while finished builds wait for merge
- [#917](https://github.com/defrex/autobuild/pull/917) — Restore local worktrees from remote archive refs

## v1.5.0 — 2026-11-09

This release adds a GitHub Issues ticket source, with support for migrating tickets, importing selected states, and storing node kinds and targets as labels and sub-issues. Tickets now carry a priority, mapped from Linear's Urgent level, so urgent ready tickets are dispatched first and appear first in the web Queue tab. New backlog and rejected lifecycle roles map to each source's native states, and linked forge issues now carry their intent into pull requests and landed commits. The release also adds triage, queue and active counts to both dashboards, ships Git with hosted dispatcher deployments, bounds several recurring store reads, and makes many tests more reliable and faster.

- [#914](https://github.com/defrex/autobuild/pull/914) — Bound hosted node observation to targeted ticket reads
- [#913](https://github.com/defrex/autobuild/pull/913) — Correct ticket-source documentation drift
- [#912](https://github.com/defrex/autobuild/pull/912) — Remove fixed-sleep races from hot-upgrade supervision tests
- [#911](https://github.com/defrex/autobuild/pull/911) — Stabilize the real-child suspend test under sandbox load
- [#910](https://github.com/defrex/autobuild/pull/910) — Capture tall website pages in ordered vertical segments
- [#909](https://github.com/defrex/autobuild/pull/909) — Give CPU-heavy unit tests headroom under concurrent verify load
- [#908](https://github.com/defrex/autobuild/pull/908) — Regenerate the GitHub Issues node's docs baseline
- [#907](https://github.com/defrex/autobuild/pull/907) — Show urgent tickets first in the web Queue tab
- [#906](https://github.com/defrex/autobuild/pull/906) — Split docs baselines by page to avoid concurrent edit conflicts
- [#905](https://github.com/defrex/autobuild/pull/905) — Reconcile ab-guide dashboard wording and installed mirrors
- [#904](https://github.com/defrex/autobuild/pull/904) — Retry transient packed installs and preserve test failure details
- [#903](https://github.com/defrex/autobuild/pull/903) — Reduce integration verification time while preserving coverage
- [#902](https://github.com/defrex/autobuild/pull/902) — Remove the incompatible-reader test's temporary checkout
- [#901](https://github.com/defrex/autobuild/pull/901) — Admit waiting integration nodes before new ticket claims
- [#900](https://github.com/defrex/autobuild/pull/900) — Record repositoryReadFacts version 38 in the registry snapshot
- [#899](https://github.com/defrex/autobuild/pull/899) — Map Linear's Urgent priority to ticket priority
- [#898](https://github.com/defrex/autobuild/pull/898) — Store and serve ticket priority in hosted tickets
- [#897](https://github.com/defrex/autobuild/pull/897) — Defer runtime identity capture until first use
- [#896](https://github.com/defrex/autobuild/pull/896) — Use bounded ticket-state counts in the interactive dispatcher
- [#895](https://github.com/defrex/autobuild/pull/895) — Keep hosted dispatch viewer guidance in one authoritative passage
- [#894](https://github.com/defrex/autobuild/pull/894) — Clarify which build naming failures permit fallback
- [#893](https://github.com/defrex/autobuild/pull/893) — Preserve hosted node branch identity during slug allocation
- [#892](https://github.com/defrex/autobuild/pull/892) — Prevent missing-directory changelog failures and recover #828
- [#891](https://github.com/defrex/autobuild/pull/891) — Bound execution-mode feed startup with canonical repository facts
- [#890](https://github.com/defrex/autobuild/pull/890) — Describe local dispatch startup failures accurately
- [#889](https://github.com/defrex/autobuild/pull/889) — Repoint removed hosted-service references to the self-hosting guide
- [#888](https://github.com/defrex/autobuild/pull/888) — Bound destination-presence evidence by queried proof closure
- [#887](https://github.com/defrex/autobuild/pull/887) — Preserve Git ancestry during remote archive recovery
- [#886](https://github.com/defrex/autobuild/pull/886) — Reuse the pinned Bun helper in hosted readiness tests
- [#885](https://github.com/defrex/autobuild/pull/885) — Align node availability fingerprints across mixed-version deferrals
- [#884](https://github.com/defrex/autobuild/pull/884) — Surface abandoned ticket preparations in dispatcher diagnostics
- [#883](https://github.com/defrex/autobuild/pull/883) — Preserve live hosted harvest sessions across dispatcher invocations
- [#882](https://github.com/defrex/autobuild/pull/882) — Release half-provisioned workspaces with missing Git objects
- [#881](https://github.com/defrex/autobuild/pull/881) — Prioritize urgent ready tickets during dispatch
- [#880](https://github.com/defrex/autobuild/pull/880) — Skip ticket-scan checkpoint reads when the journal proves deferral
- [#879](https://github.com/defrex/autobuild/pull/879) — Pin Vercel Sandbox Bun to 1.4.4 and repair reused runtimes
- [#878](https://github.com/defrex/autobuild/pull/878) — Align escalation wording with the external operator role
- [#877](https://github.com/defrex/autobuild/pull/877) — Open the dashboard before the first dispatcher run
- [#876](https://github.com/defrex/autobuild/pull/876) — Bound dispatch-upgrade state and focus status on current outcomes
- [#875](https://github.com/defrex/autobuild/pull/875) — Validate hosted Claude and Kimi secrets by metadata
- [#874](https://github.com/defrex/autobuild/pull/874) — Place native ticket paging notes with ticket-source guidance
- [#873](https://github.com/defrex/autobuild/pull/873) — Consolidate node verification context guidance
- [#872](https://github.com/defrex/autobuild/pull/872) — Keep plugin authoring host-version guidance accurate across releases
- [#871](https://github.com/defrex/autobuild/pull/871) — Repair the guide role account field table
- [#870](https://github.com/defrex/autobuild/pull/870) — Bound dispatcher deprecation warnings to configuration changes
- [#869](https://github.com/defrex/autobuild/pull/869) — Correct architecture guidance for demand-driven node restacking
- [#868](https://github.com/defrex/autobuild/pull/868) — Describe recorded control and revision facts accurately
- [#867](https://github.com/defrex/autobuild/pull/867) — Return typed conflicts when merge requests are not ready
- [#866](https://github.com/defrex/autobuild/pull/866) — Settle recovered own-build read deferrals
- [#865](https://github.com/defrex/autobuild/pull/865) — Clarify authoritative readback requirements for node merges
- [#864](https://github.com/defrex/autobuild/pull/864) — Remove website capture test output after each run
- [#863](https://github.com/defrex/autobuild/pull/863) — Judge nested plugin contract runs by outcome
- [#862](https://github.com/defrex/autobuild/pull/862) — Align guide forge plumbing with restacks and root landing
- [#861](https://github.com/defrex/autobuild/pull/861) — Skip preserved branch heads superseded by recorded rewrites
- [#860](https://github.com/defrex/autobuild/pull/860) — Keep acknowledged native squash messages current after PR edits
- [#859](https://github.com/defrex/autobuild/pull/859) — Coalesce remote PR summaries across verify cycles
- [#858](https://github.com/defrex/autobuild/pull/858) — Guard every dispatcher runner launch against no progress
- [#857](https://github.com/defrex/autobuild/pull/857) — Label build slugs as identifiers in runtime prompts
- [#856](https://github.com/defrex/autobuild/pull/856) — Document the missing runtime CLI exception in the agent guide
- [#855](https://github.com/defrex/autobuild/pull/855) — Distinguish unavailable operator presence from confirmed absence
- [#854](https://github.com/defrex/autobuild/pull/854) — Explain build-wide verify budget exhaustion accurately
- [#853](https://github.com/defrex/autobuild/pull/853) — Treat the first janitor rate limit as repository cooldown
- [#852](https://github.com/defrex/autobuild/pull/852) — Escalate empty implement contributions and rejected PR creation
- [#851](https://github.com/defrex/autobuild/pull/851) — Fail promptly when hosted ticket disconnect has no service URL
- [#850](https://github.com/defrex/autobuild/pull/850) — Move IO tests into integration and enforce in-memory unit tests
- [#849](https://github.com/defrex/autobuild/pull/849) — Require streaming monitors for the operator standing watch
- [#848](https://github.com/defrex/autobuild/pull/848) — Store GitHub node kinds and targets with labels and sub-issues
- [#847](https://github.com/defrex/autobuild/pull/847) — Make readyAssignee a source capability and support GitHub
- [#846](https://github.com/defrex/autobuild/pull/846) — Support GitHub ticket migration and selected-state imports
- [#845](https://github.com/defrex/autobuild/pull/845) — Find node child builds without reading every build's facts
- [#844](https://github.com/defrex/autobuild/pull/844) — Add a GitHub Issues ticket source
- [#843](https://github.com/defrex/autobuild/pull/843) — Route shell-wrapped kernel Git to the shipped Git
- [#842](https://github.com/defrex/autobuild/pull/842) — Carry backlog and rejected roles in hosted ticket policy
- [#841](https://github.com/defrex/autobuild/pull/841) — Add backlog and rejected lifecycle roles mapped to native states
- [#840](https://github.com/defrex/autobuild/pull/840) — Tile website verify frames to fit the artifact ceiling
- [#839](https://github.com/defrex/autobuild/pull/839) — Show the triage count in viewer dashboards
- [#837](https://github.com/defrex/autobuild/pull/837) — Guard against dispatchers using separate stores
- [#836](https://github.com/defrex/autobuild/pull/836) — Ship Git with hosted dispatcher deployments
- [#834](https://github.com/defrex/autobuild/pull/834) — Pin the terminal dashboard legend to the bottom of the screen
- [#833](https://github.com/defrex/autobuild/pull/833) — Reference node and node-targeted PR issues with keyword lines
- [#831](https://github.com/defrex/autobuild/pull/831) — Carry children's issue links into the root node's PR
- [#830](https://github.com/defrex/autobuild/pull/830) — Carry linked issue intent into PRs and landed commits
- [#829](https://github.com/defrex/autobuild/pull/829) — Persist forge issue links in hosted tickets
- [#828](https://github.com/defrex/autobuild/pull/828) — Record forge issue links on tickets
- [#827](https://github.com/defrex/autobuild/pull/827) — Show triage, queue and active counts in the terminal dashboard

## v1.4.2 — 2026-11-03

This release contains two reliability fixes. Monorepo-hosted deployments work again now that zod is declared as a dependency. When the dispatcher tries to preserve a Vercel sandbox that was only half provisioned, it now releases the sandbox instead of crashing.

- [#826](https://github.com/defrex/autobuild/pull/826) — Fix monorepo-hosted deployments by declaring zod
- [#825](https://github.com/defrex/autobuild/pull/825) — Release half-provisioned Vercel sandboxes instead of crashing the dispatcher on preservation

## v1.4.1 — 2026-11-03

This release makes Autobuild quieter and more dependable to run: idle ticks that only repeat standing ticket diagnostics are now suppressed, and the dashboard journals a single render warning per failure streak instead of one for every failure. Dispatch assets now ship from the published hosted-service build. The operator guidance in `ab-operate` and `ab-guide` now says to run an unbounded `ab watch` only under a per-line monitor, and otherwise to use `--count 1` and re-arm from the trailing cursor, so a blocked build can no longer leave a watch that never exits. Documentation for self-hosting the service, which is unsupported, has also moved out of the public website.

- [#823](https://github.com/defrex/autobuild/pull/823) — Document unsupported service self-hosting outside the public website
- [#822](https://github.com/defrex/autobuild/pull/822) — Ship dispatch assets from the published hosted-service build
- [#821](https://github.com/defrex/autobuild/pull/821) — Run producers on Claude and reviewers on GPT for this repository
- [#819](https://github.com/defrex/autobuild/pull/819) — Suppress idle ticks that repeat standing ticket diagnostics
- [#818](https://github.com/defrex/autobuild/pull/818) — Journal one dashboard render warning per failure streak
- Tell operators to bound `ab watch` under exit-only harnesses: `ab-operate` and `ab-guide` now run the standing watch unbounded only under a per-line monitor, and otherwise use `--count 1` and re-arm from the trailing cursor, because an unbounded watch never exits on a blocked build.

## v1.4.0 — 2026-11-02

This release makes hosted operation more efficient and reliable: event and history reads are now bounded, including dashboard warm-restore catch-up, and resumed `ab watch` and `ab wait` sessions work correctly against hosted stores with gapless cursor resume. Hosted dispatch gains a viewer mode, with `ab dispatch --viewer`, a persistent indicator, and viewer mode as the default for hosted-dispatched projects, plus a backward-compatibility window for older hosted clients. Build robustness also improves: unpublished commits survive workspace replacement, pending kernel work resumes after execution ends, oversized store writes fail cleanly instead of retrying, and a lost rewrite publication no longer stalls every dispatcher tick. Safety checks are tighter too, with credentials verified before dispatch and exact repository identity required before a project can be deleted.

- [#816](https://github.com/defrex/autobuild/pull/816) — Bound dashboard warm-restore catch-up reads
- [#815](https://github.com/defrex/autobuild/pull/815) — Route bounded history reads through the hosted service, fixing resumed `ab watch`/`ab wait` against hosted stores
- [#814](https://github.com/defrex/autobuild/pull/814) — Default hosted-dispatched projects to viewer mode
- [#813](https://github.com/defrex/autobuild/pull/813) — Bound hosted event reads and preserve gapless cursor resume
- [#812](https://github.com/defrex/autobuild/pull/812) — Resume pending kernel work after execution ends
- [#811](https://github.com/defrex/autobuild/pull/811) — Preserve unpublished commits across workspace replacement
- [#810](https://github.com/defrex/autobuild/pull/810) — Add ab dispatch --viewer with a persistent viewer indicator
- [#809](https://github.com/defrex/autobuild/pull/809) — Record hosted dispatch placement as a durable project fact
- [#807](https://github.com/defrex/autobuild/pull/807) — Treat oversized store writes as non-retryable phase failures
- [#806](https://github.com/defrex/autobuild/pull/806) — Bound replay retention so large changes can reach verification
- [#805](https://github.com/defrex/autobuild/pull/805) — Make ui-app verification complete in Vercel Sandbox
- [#802](https://github.com/defrex/autobuild/pull/802) — Observe target heads only from the remote, never from local refs
- [#801](https://github.com/defrex/autobuild/pull/801) — Check account credentials before dispatching work
- [#800](https://github.com/defrex/autobuild/pull/800) — Enforce a backward-compatibility window for hosted clients
- [#799](https://github.com/defrex/autobuild/pull/799) — Publish reconcile archives when commits exist only on the remote
- [#798](https://github.com/defrex/autobuild/pull/798) — Make the website Copy as Markdown test deterministic
- [#797](https://github.com/defrex/autobuild/pull/797) — Suppress journal events for unchanged ticket scans
- [#796](https://github.com/defrex/autobuild/pull/796) — Require exact repository identity before deleting a project
- [#795](https://github.com/defrex/autobuild/pull/795) — Avoid historical hosted ticket lookups during grooming
- [#794](https://github.com/defrex/autobuild/pull/794) — Stop retrying rewrite publications recorded lost, which ended every dispatcher tick

## v1.3.0 — 2026-10-29

This release lets hosted clients and servers run different reducer versions: remote clients now accept any reduced value their own shape can represent, and published 1.2.0 clients keep working because the service answers them from a frozen 1.2.0 catalog, though 1.2.0 users should still upgrade. Recurring store reads now have tighter bounds across hosted ticket listing, dashboard snapshot uploads, parked-build config reads, presence evidence and observation sampling. Dispatching is more resilient: watch keeps running through tick-reporting outages, ticket claims are recovered when build preparation fails, unfinished reconciles resume before revised specs are replanned, and hosted forge cooldowns are bounded and come with audited operator recovery. Credential handling also improves, with local account credentials kept out of Claude process arguments and hosted ChatGPT credentials refreshed before they expire.

- [#793](https://github.com/defrex/autobuild/pull/793) — Suppress dispatcher loss reports for runs with recorded stops
- [#791](https://github.com/defrex/autobuild/pull/791) — Keep dispatch watch running through tick-reporting outages
- [#790](https://github.com/defrex/autobuild/pull/790) — Resume unfinished reconcile before replanning revised specs
- [#789](https://github.com/defrex/autobuild/pull/789) — Keep local account credentials out of Claude process arguments
- [#788](https://github.com/defrex/autobuild/pull/788) — Refresh hosted ChatGPT credentials near expiry and honor provider floors
- [#787](https://github.com/defrex/autobuild/pull/787) — Avoid repeated preparation for unavailable presence requests
- [#786](https://github.com/defrex/autobuild/pull/786) — Bound hosted forge cooldowns and add audited operator recovery
- [#785](https://github.com/defrex/autobuild/pull/785) — Bound destination presence evidence and avoid unrelated invalidation
- [#784](https://github.com/defrex/autobuild/pull/784) — Reuse the dispatcher tick view for observation sampling
- [#783](https://github.com/defrex/autobuild/pull/783) — Bound hosted ticket listing queries when tickets have targets
- [#782](https://github.com/defrex/autobuild/pull/782) — Bound dashboard snapshot uploads and retained run identities
- [#781](https://github.com/defrex/autobuild/pull/781) — Recover ticket claims when build preparation fails
- [#780](https://github.com/defrex/autobuild/pull/780) — Avoid repeated pinned-config reads for unchanged parked builds
- [#779](https://github.com/defrex/autobuild/pull/779) — Avoid serializing hosted ticket reads behind state seeding
- Accept reducer version skew between hosted clients and servers. Remote clients now accept any reduced value their own shape can represent instead of requiring an exact reducer version, so an older or newer server no longer breaks reads. Published 1.2.0 clients keep working against newer servers: the service answers them from a frozen 1.2.0 catalog. **Upgrade hosted clients from 1.2.0**: 1.2.0 still rejects values that gained an event type it does not know.

## v1.2.0 — 2026-10-28

This release builds out hosted projects. Hosted dispatcher ticks can now use encrypted project secrets, which operators manage from a new write-only Settings view, and they can delete a hosted project along with its remote state. Agent runtimes can now bill through subscription accounts, including ChatGPT subscriptions with single-owner token refresh, and connection links now open directly and require an organization assignment. Much of the release limits how much database reading recurring work can do: server-reduced answers are now canonical, idle hot-upgrade probes cost one store request, project liveness is checked once per request, ticket listings use native paging where the source supports it, and the hosted cron dispatcher's credentials and storage are now bounded. Other changes document the hosted protocols, make this repository's verify suite pass in Vercel Sandbox, and capture confirmation dialogs as modals with their backdrop.

- [#778](https://github.com/defrex/autobuild/pull/778) — Share fresh provider lookups when filing harvest ledger entries
- [#777](https://github.com/defrex/autobuild/pull/777) — Bound hosted cron dispatcher credentials and storage
- [#775](https://github.com/defrex/autobuild/pull/775) — Bound idle hot-upgrade probes to one store request
- [#774](https://github.com/defrex/autobuild/pull/774) — Make server reducer answers canonical
- [#773](https://github.com/defrex/autobuild/pull/773) — Check hosted project liveness once per request
- [#772](https://github.com/defrex/autobuild/pull/772) — Page ticket listings natively in sources that support it
- [#771](https://github.com/defrex/autobuild/pull/771) — Capture confirmation dialogs as modals with their backdrop
- [#770](https://github.com/defrex/autobuild/pull/770) — Add Settings for write-only project secret management
- [#769](https://github.com/defrex/autobuild/pull/769) — Make this repository's verify suite green in Vercel Sandbox
- [#768](https://github.com/defrex/autobuild/pull/768) — Delete hosted projects and their remote state from Projects
- [#767](https://github.com/defrex/autobuild/pull/767) — Add ChatGPT subscription accounts with single-owner refresh
- [#766](https://github.com/defrex/autobuild/pull/766) — Open connection links directly and require organization assignment
- [#765](https://github.com/defrex/autobuild/pull/765) — Add subscription billing accounts for agent runtimes
- [#764](https://github.com/defrex/autobuild/pull/764) — Add encrypted project secrets to hosted dispatcher ticks
- [#763](https://github.com/defrex/autobuild/pull/763) — Document hosted protocols and remove server deployment guidance

## v1.1.0 — 2026-10-26

This release runs verify steps in concurrent stages with opt-in fail-fast, re-pins verify configuration each cycle, and protects concurrent stages through effective config deposits. Merge terminology now replaces landing everywhere: `ab merge`, `[[merge]]` rules, MCP `merges.list` and `ab wait --for node-merged` are the new names, the old landing names still work as deprecated aliases, and `ab upgrade` migrates the config key. Each agent session now gets its own context directory under `.ab/`, so repository-authored skills must read hydrated inputs from `$AB_CONTEXT_DIR` instead of hardcoded `.ab/<file>` paths. The hosted side adds organization-scoped access with super-user and access management pages, the web dashboard moves to ANSI in light and dark, and reliability improves through transient-failure retries for restack and reconcile, orderly dispatcher handoffs no longer reported as lost, the embedded hosted operator runner removed, and an end to leaked temporary directories.

- [#759](https://github.com/defrex/autobuild/pull/759) — Show merge targets and distance on dashboard slug lines
- [#758](https://github.com/defrex/autobuild/pull/758) — Stop leaking temporary directories from tests and build sessions
- [#757](https://github.com/defrex/autobuild/pull/757) — Use merge vocabulary across public interfaces
- [#755](https://github.com/defrex/autobuild/pull/755) — Withdraw operator presence when a flagged watch is terminated
- [#754](https://github.com/defrex/autobuild/pull/754) — Protect concurrent verify stages through effective config deposits
- [#752](https://github.com/defrex/autobuild/pull/752) — Stop reporting orderly dispatcher handoffs as dispatcher.lost
- [#751](https://github.com/defrex/autobuild/pull/751) — Retry transient restack and reconcile publication failures with backoff
- [#750](https://github.com/defrex/autobuild/pull/750) — Allow untracked files during restack and reconcile publication
- [#748](https://github.com/defrex/autobuild/pull/748) — Re-pin verify config each cycle and handle stale plan selections
- [#747](https://github.com/defrex/autobuild/pull/747) — Remove the embedded hosted operator runner
- [#746](https://github.com/defrex/autobuild/pull/746) — Isolate phase-context subprocess fixtures from inherited context
- [#745](https://github.com/defrex/autobuild/pull/745) — Keep dashboard input raw across generation exits
- [#741](https://github.com/defrex/autobuild/pull/741) — Capture web dashboard frames at full document height
- [#740](https://github.com/defrex/autobuild/pull/740) — Let scoped node verifiers load contributor context
- [#737](https://github.com/defrex/autobuild/pull/737) — Group this repository's verify steps into resource-safe stages
- [#736](https://github.com/defrex/autobuild/pull/736) — Run verify steps in concurrent stages with opt-in fail-fast
- [#734](https://github.com/defrex/autobuild/pull/734) — Add organization access management pages
- [#731](https://github.com/defrex/autobuild/pull/731) — Move the web dashboard to ANSI in light and dark
- [#730](https://github.com/defrex/autobuild/pull/730) — Add advisory operator presence to repository-wide watches
- [#729](https://github.com/defrex/autobuild/pull/729) — Give each agent session its own context directory
- [#727](https://github.com/defrex/autobuild/pull/727) — Scope hosted access by organization and add super-user management
- [#726](https://github.com/defrex/autobuild/pull/726) — Read hydrated context from AB_CONTEXT_DIR in local verifier skills
- [#725](https://github.com/defrex/autobuild/pull/725) — Split verification into build and integration steps, keep database-backed tests out of the unit suite, and rename the UI verify steps to ui-tui, ui-app and ui-website
- [#723](https://github.com/defrex/autobuild/pull/723) — Keep seconds visible on dashboard timers past one hour
- Use `ab merge` / `ab merges`, `[[merge]]` rules, MCP `merges.list`, and the `merge` action on `builds.control`. The old `land` / `landings` commands, `[[landing]]`, `landings.list`, and `land` action remain compatible deprecated aliases. `ab upgrade` migrates the config key. `ab wait --for node-merged` replaces `node-landed`, which remains an alias. Dashboard and documentation terminology now consistently says merge.

Build sessions now hydrate inputs under `.ab/<phase>/` (or `.ab/verify-<step>/`
and `.ab/finalize-<step>/`). Repository-authored skills must replace hardcoded
hydrated `.ab/<file>` paths with `$AB_CONTEXT_DIR/<file>`. Custom output scratch
may still live elsewhere under `.ab/`.

## v1.0.1 — 2026-10-24

This release fixes a compatibility problem between the PostgreSQL store and Bun 1.4.4. When the store retried statements after a cached-plan failure, Bun 1.4.4 rejected them with an `ERR_INVALID_ARG_VALUE` error, and those retries now succeed.

- [#722](https://github.com/defrex/autobuild/pull/722) — Fix PostgreSQL store cached-plan retries on Bun 1.4.4, which rejected the retried statements with `ERR_INVALID_ARG_VALUE`

## v1.0.0 — 2026-10-24

This release introduces the integration tree model. Node tickets open integration branches, cascade parent changes to their descendants, verify complete nodes, and land guarded stacks under a declarative landing policy, and both dashboards show this progress. Running dispatchers now upgrade themselves from immutable cached runtime generations: they drain in-flight builds, show handoffs, and roll back after repeated takeover failures, while live agent sessions suspend and resume natively across runner stops, pauses, and phase boundaries. Autobuild also recovers better from forge failures and rate limits, polls GitHub and the store less often when idle, and gains a full documentation site with concept guides, adapter and CLI references, and a configuration reference generated from the config schema. If you are upgrading from 1.0.0-beta.3 or earlier, stop the dispatcher gracefully, let it drain, and restart it once to adopt the new launcher.

- [#721](https://github.com/defrex/autobuild/pull/721) — Define acceptance checks and constrain e2e suite creation
- [#720](https://github.com/defrex/autobuild/pull/720) — Show active rollback holds in both dashboards
- [#719](https://github.com/defrex/autobuild/pull/719) — Poll idle integration nodes on GitHub less often
- [#718](https://github.com/defrex/autobuild/pull/718) — Update self-hosting procedures for automatic dispatcher upgrades
- [#717](https://github.com/defrex/autobuild/pull/717) — Read each GitHub fact once per tick, conditionally
- [#716](https://github.com/defrex/autobuild/pull/716) — Relaunch remote sandbox runners at runtime phase boundaries
- [#715](https://github.com/defrex/autobuild/pull/715) — Prove node verification failures report attention with provenance
- [#714](https://github.com/defrex/autobuild/pull/714) — Relaunch local build runners at runtime phase boundaries
- [#713](https://github.com/defrex/autobuild/pull/713) — Teach charter-style node tickets and iteration inside nodes
- [#712](https://github.com/defrex/autobuild/pull/712) — Roll back dispatcher runtimes after repeated takeover failures
- [#711](https://github.com/defrex/autobuild/pull/711) — Show handoffs and draining builds in both dashboards
- [#710](https://github.com/defrex/autobuild/pull/710) — Treat hand-pushed node commits as authorized maintainer intent
- [#709](https://github.com/defrex/autobuild/pull/709) — Raise operator attention for failed integration verification
- [#708](https://github.com/defrex/autobuild/pull/708) — Drain in-flight builds during dispatcher upgrades
- [#707](https://github.com/defrex/autobuild/pull/707) — Give node verifiers the specs of contributing builds
- [#705](https://github.com/defrex/autobuild/pull/705) — Allow operators to revise node specs without an escalation
- [#704](https://github.com/defrex/autobuild/pull/704) — Follow the base branch in source mode
- [#703](https://github.com/defrex/autobuild/pull/703) — Suspend and natively resume local harvest turns
- [#702](https://github.com/defrex/autobuild/pull/702) — Upgrade running dispatchers through durable generation cutover
- [#701](https://github.com/defrex/autobuild/pull/701) — Gate this repository's builds on documentation drift
- [#700](https://github.com/defrex/autobuild/pull/700) — Refresh concept documentation for the operator agent
- [#699](https://github.com/defrex/autobuild/pull/699) — Document ticket, agent runtime, and workspace adapters
- [#698](https://github.com/defrex/autobuild/pull/698) — Add CLI, upgrading, troubleshooting and glossary reference pages
- [#697](https://github.com/defrex/autobuild/pull/697) — Run dispatch from immutable cached runtime generations. **Upgrading from 1.0.0-beta.3 or earlier: gracefully restart the launcher manually to adopt this change.** Stop a running `ab dispatch` with Ctrl-C (or SIGTERM), let it drain, and start it again on the new version. Earlier dispatchers have no launcher, so they cannot adopt it automatically; later upgrades with an unchanged launcher contract are picked up without a restart.
- [#696](https://github.com/defrex/autobuild/pull/696) — Document infrastructure seams and the plugin authoring workflow
- [#695](https://github.com/defrex/autobuild/pull/695) — Add a verification concept guide
- [#694](https://github.com/defrex/autobuild/pull/694) — Document Autobuild around the operator agent
- [#693](https://github.com/defrex/autobuild/pull/693) — Generate the configuration reference from the config schema
- [#692](https://github.com/defrex/autobuild/pull/692) — Document shipped skills, customization, and upgrade behavior
- [#691](https://github.com/defrex/autobuild/pull/691) — Prefer fewer, larger tickets cut at seams in the spec standard
- [#690](https://github.com/defrex/autobuild/pull/690) — Generate the docs site from canonical Markdown sources
- [#689](https://github.com/defrex/autobuild/pull/689) — Reserve operator for the driving role in SPEC, skills and CLI help
- [#688](https://github.com/defrex/autobuild/pull/688) — Preserve in-flight builds across ticket-source migrations
- [#686](https://github.com/defrex/autobuild/pull/686) — Record runtime identity for dispatcher runs and runner attaches
- [#685](https://github.com/defrex/autobuild/pull/685) — Batch Linear ticket exports and wait out rate limits
- [#684](https://github.com/defrex/autobuild/pull/684) — Restack integration nodes only when needed
- [#683](https://github.com/defrex/autobuild/pull/683) — Add Copy as Markdown to every docs page
- [#682](https://github.com/defrex/autobuild/pull/682) — Keep the dispatcher running after repository read failures
- [#681](https://github.com/defrex/autobuild/pull/681) — Recover from persistent forge failures and rate limits
- [#680](https://github.com/defrex/autobuild/pull/680) — Count distinct verify failures and defer unreadable phase sessions
- [#679](https://github.com/defrex/autobuild/pull/679) — Confirm forge publications and preserve change identity across rewrites
- [#678](https://github.com/defrex/autobuild/pull/678) — Explain integration builds in dashboard detail views
- [#677](https://github.com/defrex/autobuild/pull/677) — Show integration progress in dashboard rows
- [#676](https://github.com/defrex/autobuild/pull/676) — Tolerate newer facts and reductions within the supported window
- [#675](https://github.com/defrex/autobuild/pull/675) — Teach ticket-filing skills to choose an integration destination
- [#674](https://github.com/defrex/autobuild/pull/674) — Lay out docs pages as a standard documentation site
- [#673](https://github.com/defrex/autobuild/pull/673) — Recommend per-build fragments in setup guidance
- [#671](https://github.com/defrex/autobuild/pull/671) — Use the runner's CLI inside build sessions
- [#670](https://github.com/defrex/autobuild/pull/670) — Share the website header across landing and docs pages
- [#669](https://github.com/defrex/autobuild/pull/669) — Bound the website capture unit test to four real landing frames
- [#668](https://github.com/defrex/autobuild/pull/668) — Prevent integration runners from starving behind blocked descendants
- [#667](https://github.com/defrex/autobuild/pull/667) — Make pause suspend live sessions immediately
- [#666](https://github.com/defrex/autobuild/pull/666) — Document and diagnose self-hosted dispatcher updates
- [#665](https://github.com/defrex/autobuild/pull/665) — Record changelog entries as per-PR fragments
- [#664](https://github.com/defrex/autobuild/pull/664) — Suspend live sessions on runner stop and resume them natively
- [#663](https://github.com/defrex/autobuild/pull/663) — Show the integration tree on the landing page
- [#662](https://github.com/defrex/autobuild/pull/662) — Record native agent session handles for cross-process continuation
- [#661](https://github.com/defrex/autobuild/pull/661) — Keep review ranges scoped to each build after restacks
- [#660](https://github.com/defrex/autobuild/pull/660) — Document operating, seams and configuration on the website
- [#659](https://github.com/defrex/autobuild/pull/659) — Document builds, dispatch, integration and tickets on the website
- [#657](https://github.com/defrex/autobuild/pull/657) — Add a documentation section to the website
- [#655](https://github.com/defrex/autobuild/pull/655) — Extend website capture coverage to docs and animated figures
- [#654](https://github.com/defrex/autobuild/pull/654) — Recommend project-pinned Autobuild installation
- [#653](https://github.com/defrex/autobuild/pull/653) — Keep the terminal dashboard live when its pane loses focus
- [#652](https://github.com/defrex/autobuild/pull/652) — Pin release install commands as exact dev dependencies
- [#651](https://github.com/defrex/autobuild/pull/651) — Restore remote audit signals for 1.0 clients
- [#650](https://github.com/defrex/autobuild/pull/650) — Treat prerelease versions as members of their release line
- [#649](https://github.com/defrex/autobuild/pull/649) — Release prerelease versions under their own npm dist-tag
- [#648](https://github.com/defrex/autobuild/pull/648) — Document the integration tree model end to end for 1.0
- [#647](https://github.com/defrex/autobuild/pull/647) — Show the integration tree and landing consent queue
- [#646](https://github.com/defrex/autobuild/pull/646) — Make landing policy declarative with durable hold and land controls
- [#645](https://github.com/defrex/autobuild/pull/645) — Check forge readiness before builds encounter incompatible settings
- [#644](https://github.com/defrex/autobuild/pull/644) — Allow open integration nodes to move to a new parent
- [#643](https://github.com/defrex/autobuild/pull/643) — Verify complete integration nodes and land guarded linear stacks
- [#642](https://github.com/defrex/autobuild/pull/642) — Gate blockers on change presence in the dependent's target
- [#641](https://github.com/defrex/autobuild/pull/641) — Cascade parent changes through descendant node branches
- [#640](https://github.com/defrex/autobuild/pull/640) — Restack leaf builds at verify entry and while awaiting landing
- [#639](https://github.com/defrex/autobuild/pull/639) — Open integration node branches and route targeted builds
- [#638](https://github.com/defrex/autobuild/pull/638) — Support node kinds and targets in hosted tickets
- [#637](https://github.com/defrex/autobuild/pull/637) — Skip unchanged dashboard reads with repository change positions
- [#636](https://github.com/defrex/autobuild/pull/636) — Reconcile builds by replaying one change onto the refreshed base
- [#635](https://github.com/defrex/autobuild/pull/635) — Pause unfocused dashboard polling and relax idle refreshes
- [#634](https://github.com/defrex/autobuild/pull/634) — Reduce idle dispatcher ticks to six store requests
- [#633](https://github.com/defrex/autobuild/pull/633) — Add node tickets and source-local integration targets
- [#632](https://github.com/defrex/autobuild/pull/632) — Preserve stable build identity across squash landings
- [#631](https://github.com/defrex/autobuild/pull/631) — Reduce hosted authentication and repository read overhead
- [#630](https://github.com/defrex/autobuild/pull/630) — Scope hosted project build listings in Postgres

## v0.14.0 — 2026-10-17

This release is mostly about performance and efficiency. Reducer values are now served from persisted state, and that is the default read path, so reads no longer have to rebuild state from the full event log. The interactive dashboard reads repository events incrementally instead of re-reading them, and the dispatcher no longer emits idle ticks when nothing has changed, which cuts redundant work and noise.

- [#629](https://github.com/defrex/autobuild/pull/629) — Make persisted reducer values the default read path
- [#628](https://github.com/defrex/autobuild/pull/628) — Serve reducer values from persisted state
- [#627](https://github.com/defrex/autobuild/pull/627) — Suppress unchanged idle dispatcher ticks
- [#626](https://github.com/defrex/autobuild/pull/626) — Read interactive dashboard repository events incrementally

## v0.13.0 — 2026-10-16

This release separates hosted tickets from build storage, so local builds can now use a hosted ticket service through the `[tickets] url` setting or `ab connect --tickets URL`. Hosted tickets also get readable project-scoped IDs, custom states, attachments stored on the ticket service, revision-checked writes with a guarded editor flow, and comment reading from both the CLI and MCP. Hosted policy now defaults to the states triage, ready, doing and done, but existing tickets keep their names and you can configure the old state names explicitly. On reliability, the dispatcher now makes decisions from each build's pinned pipeline, runners stop relaunching after three executions with no progress, and self-upgrade works with Bun isolated installs. You can also export tickets in a portable format and migrate between ticket sources with a migration that can resume.

- [#625](https://github.com/defrex/autobuild/pull/625) — Add portable ticket export and resumable source migration
- [#624](https://github.com/defrex/autobuild/pull/624) — Stop runner relaunch loops after three executions without progress
- [#623](https://github.com/defrex/autobuild/pull/623) — Fix self-upgrade for Bun isolated installs
- [#622](https://github.com/defrex/autobuild/pull/622) — Use build-pinned pipelines for dispatcher decisions
- [#619](https://github.com/defrex/autobuild/pull/619) — Assign readable project-scoped IDs to hosted tickets
- [#621](https://github.com/defrex/autobuild/pull/621) — Store hosted ticket attachments on the ticket service
- [#620](https://github.com/defrex/autobuild/pull/620) — Add custom states for hosted tickets

- [#618](https://github.com/defrex/autobuild/pull/618) — Add revision-checked ticket writes and a guarded editor flow

- [#617](https://github.com/defrex/autobuild/pull/617) — Decouple hosted tickets from build storage
- Hosted tickets support local builds through `[tickets] url` and `ab connect --tickets URL`.
  New hosted policy defaults to `triage`, `ready`, `doing`, `done`; `readyState` is optional
  for hosted. To retain former names configure `triageState = "Backlog"`,
  `claimedState = "Doing"`, `doneState = "Done"` and your `readyState` explicitly.
  Existing ticket rows are never renamed; legacy uploaded policy retains its old defaults
  until independent policy is published.

- [#616](https://github.com/defrex/autobuild/pull/616) — Read hosted ticket comments through CLI and MCP

## v0.12.0 — 2026-10-16

This release makes the hosted service multi-project and secure. It adds a durable project registry, project connections that you approve in the browser, and project credentials that can be revoked, with tickets and agent credentials scoped to their authenticated project, build, or session. The full hosted service can now be deployed on its own to Vercel, and hosted clients are accepted as long as they fall within a release-line compatibility window. Operators also get smaller workflow improvements: repositories can configure verification to run after reconcile, PR summaries are combined into one bounded comment per build, watch defaults report conditions that need action, and repeated dispatch failures are capped by a human retry budget.

- [#615](https://github.com/defrex/autobuild/pull/615) — Scope agent credentials to their build or session
- [#614](https://github.com/defrex/autobuild/pull/614) — Allow repositories to configure verification after reconcile
- [#613](https://github.com/defrex/autobuild/pull/613) — Scope hosted tickets to authenticated projects
- [#612](https://github.com/defrex/autobuild/pull/612) — Add browser-approved hosted project connections
- [#611](https://github.com/defrex/autobuild/pull/611) — Enforce revocable project credentials across hosted machine routes
- [#608](https://github.com/defrex/autobuild/pull/608) — Add a durable hosted project registry

- [#610](https://github.com/defrex/autobuild/pull/610) — Accept hosted clients within a release-line compatibility window
- [#609](https://github.com/defrex/autobuild/pull/609) — Package the full hosted service for standalone Vercel deployments
- [#607](https://github.com/defrex/autobuild/pull/607) — Coalesce PR summaries into one bounded comment per build
- [#606](https://github.com/defrex/autobuild/pull/606) — Make watch defaults report actionable operator conditions
- [#605](https://github.com/defrex/autobuild/pull/605) — Bound persistent dispatch failures with a human retry budget

## v0.11.0 — 2026-10-15

This release makes dispatching more resilient and much lighter on Linear's API quota. Dispatch now skips redundant dependency reads, batches the rest, and paginates ready listings. When Linear rate-limits a request, ready tickets are no longer claimed by mistake. Ticket-source scans now run separately from dispatcher ticks, degradation and recovery are recorded durably and shown to operators, and both the operator surfaces and terminal dashboards show which dispatcher owns the work, including persistent standby ownership and reports of lost dispatchers.

- [#603](https://github.com/defrex/autobuild/pull/603) — Show persistent dispatcher standby ownership in terminal dashboards
- [#602](https://github.com/defrex/autobuild/pull/602) — Expose dispatcher ownership and report lost dispatchers
- [#601](https://github.com/defrex/autobuild/pull/601) — Separate ticket-source scans from dispatcher ticks
- [#600](https://github.com/defrex/autobuild/pull/600) — Surface durable ticket-source degradation and recovery
- [#599](https://github.com/defrex/autobuild/pull/599) — Batch Linear dependency reads and paginate ready listings
- [#598](https://github.com/defrex/autobuild/pull/598) — Handle Linear rate limits without claiming ready tickets
- [#597](https://github.com/defrex/autobuild/pull/597) — Prune redundant dependency reads during dispatch

## v0.10.1 — 2026-10-14

This release makes the ab-operate skill model-invocable, so an agent can load it on its own when it takes on the orchestrator role. That works the same way for local orchestration through the ab CLI and for hosted orchestration through the MCP connector. Any agent that drives Autobuild now finds its operating guidance automatically, with no manual setup step.

- [#596](https://github.com/defrex/autobuild/pull/596) — Make ab-operate model-invocable for local and hosted orchestration

## v0.10.0 — 2026-10-13

This release cuts the cost of reading build state. Reducers are now incremental, the dispatcher builds its repository view once and refreshes it by cursor, and reducer snapshots are cached in the build store. Together these let cold starts skip full log replay and let quiet dispatcher ticks and idle operator dashboard polls read no event rows at all. The file tracker now treats every directory as a ticket state, adds `ab ticket states` and `ab ticket state create`, and teaches the ab-tickets skill about the icebox and custom states. A new `[tickets].readyAssignee` setting gates Linear readiness on a single assignee, and self-update now recognises devDependencies installs.

- [#595](https://github.com/defrex/autobuild/pull/595) — Add [tickets].readyAssignee to gate Linear readiness on one assignee
- [#594](https://github.com/defrex/autobuild/pull/594) — Let self-update recognise devDependencies installs and keep the consumer's section
- [#593](https://github.com/defrex/autobuild/pull/593) — Derive every operator read from the snapshot-backed repository view
- Serve the operator dashboard, status, Harvest status and build listings from the snapshot-backed repository view, so a poll reads no event rows at idle and only the new rows after new events; a work build's reducer snapshots now live in one atomic `work` row, so the first poll after upgrading replays each active or aborted build once
- [#592](https://github.com/defrex/autobuild/pull/592) — Cache reducer state snapshots in the build store so cold starts skip full log replay
- Store reducer snapshots, a cache the event log regenerates, and restore the dispatcher's view from them so a quiet tick reads no event rows
- [#591](https://github.com/defrex/autobuild/pull/591) — Build the dispatcher's repository view once and refresh it by cursor each tick
- [#590](https://github.com/defrex/autobuild/pull/590) — Make every event-array reducer incremental
- [#589](https://github.com/defrex/autobuild/pull/589) — Teach the ab-tickets skill about the icebox and custom states
- [#588](https://github.com/defrex/autobuild/pull/588) — Read only builds that still have work in the dispatcher tick
- [#587](https://github.com/defrex/autobuild/pull/587) — Add `ab ticket states` and `ab ticket state create`
- [#586](https://github.com/defrex/autobuild/pull/586) — Make every directory under the file tracker root a ticket state

## v0.9.0 — 2026-10-03

This release introduces ticket assets, which are files and folders attached to a ticket and stored in the BuildStore, frozen into the build at claim, and exported from designs by the skills during grooming. It also adds a durable embedded orchestrator over the shared tool registry, PR-only publication from operator sandboxes through a hosted sandbox backend, and sessions that wake on repository-journal events. The hosted dispatcher, store, operator, and ticket servers now ship as separate packages from core, the Vercel Sandbox provider is available as a plugin, each build pins its pipeline config to its own branch, and `ab wait` long-polls remote stores. Dashboard cost now stays flat as finished builds accumulate because journal reads are bounded, the published tarballs are tighter and better guarded, and a new one-page marketing site comes with its own visual verify step.

- [#585](https://github.com/defrex/autobuild/pull/585) — Treat a missing runtime CLI as alternate-eligible
- [#584](https://github.com/defrex/autobuild/pull/584) — Give the marketing site's wide figures a portrait layout on phones
- [#583](https://github.com/defrex/autobuild/pull/583) — Space marketing-site sections 288px apart, drop the rules, close on GitHub alone
- [#582](https://github.com/defrex/autobuild/pull/582) — Teach the skills to export designs into ticket assets at grooming
- [#581](https://github.com/defrex/autobuild/pull/581) — Freeze ticket assets into the build at claim
- [#580](https://github.com/defrex/autobuild/pull/580) — Glide the seam knob and select Codex in the fully remote state
- [#579](https://github.com/defrex/autobuild/pull/579) — Add a website visual verify step with a headless capture and repo-local skill
- [#578](https://github.com/defrex/autobuild/pull/578) — Add ticket assets: files and folders attached to a ticket, stored in the BuildStore
- [#577](https://github.com/defrex/autobuild/pull/577) — Add the one-page Autobuild marketing site as a private static package
- [#576](https://github.com/defrex/autobuild/pull/576) — Add missing-code and route-wrapper consent frames to the capture
- [#575](https://github.com/defrex/autobuild/pull/575) — Lengthen the UNKNOWN mergeability re-query budget (AUT-392)
- [#573](https://github.com/defrex/autobuild/pull/573) — Bound or consciously accept the remaining unbounded journal reads
- [#572](https://github.com/defrex/autobuild/pull/572) — Route remaining journal reads through readRepoEventsIfRecorded
- Route the remaining hand-rolled missing-record journal reads through readRepoEventsIfRecorded (AUT-543)
- [#571](https://github.com/defrex/autobuild/pull/571) — Close declared-side blind spots in the schema-parity test (AUT-544)
- [#570](https://github.com/defrex/autobuild/pull/570) — Keep Postgres migration tests bounded as schema versions accumulate
- [#569](https://github.com/defrex/autobuild/pull/569) — State what the schema pin enforces and catch checksum-only re-pins
- [#568](https://github.com/defrex/autobuild/pull/568) — Pin operator()'s Better Auth client-name lookup contract (AUT-549)
- [#567](https://github.com/defrex/autobuild/pull/567) — Pin the record-before-digest read order in the between-reads test
- [#566](https://github.com/defrex/autobuild/pull/566) — Close getRepoStateEvents anchor/selection race (AUT-551)
- [#565](https://github.com/defrex/autobuild/pull/565) — Drop the dead patches/ directory from the packed distribution
- [#564](https://github.com/defrex/autobuild/pull/564) — Widen the packed-set guard to optional and peer dependencies
- [#563](https://github.com/defrex/autobuild/pull/563) — Reject capabilities.requiredEnv groups that carry neither dispatchMessage nor validationMessage
- [#562](https://github.com/defrex/autobuild/pull/562) — Give describeEnvironment providers a defined config argument
- [#561](https://github.com/defrex/autobuild/pull/561) — Extend the plugin workspace-provider factory context (AUT-560)
- [#560](https://github.com/defrex/autobuild/pull/560) — Harden the distribution-refresh tests (AUT-557)
- [#559](https://github.com/defrex/autobuild/pull/559) — Retry PostgresTicketSource on cached-plan invalidation (AUT-559)
- [#558](https://github.com/defrex/autobuild/pull/558) — Make the git-worktree readiness call site strict via a guest option
- [#557](https://github.com/defrex/autobuild/pull/557) — Restore workspace plugin symlink after a local deploy:build
- [#556](https://github.com/defrex/autobuild/pull/556) — Correct trace-depth labels from 'six ups' to seven '..' components
- [#555](https://github.com/defrex/autobuild/pull/555) — Deny test files from the vercel-sandbox packed tarball (AUT-564)
- [#554](https://github.com/defrex/autobuild/pull/554) — Remove full-input code-point materialization from clientNameProblem
- [#553](https://github.com/defrex/autobuild/pull/553) — Derive [orchestrator] doc-coverage expectations from schema
- [#552](https://github.com/defrex/autobuild/pull/552) — Serve sandbox.* tools from a hosted operator-sandbox backend
- [#551](https://github.com/defrex/autobuild/pull/551) — Make publish's unresolvable-commit refusal reachable via --quiet
- [#550](https://github.com/defrex/autobuild/pull/550) — Wake durable sessions from repository-journal attention events
- [#549](https://github.com/defrex/autobuild/pull/549) — Pin the AUT-342 orchestrator wiring hop (HostedStoreServiceOptions)
- [#548](https://github.com/defrex/autobuild/pull/548) — Define origin mode's plugin candidate-root semantics
- [#546](https://github.com/defrex/autobuild/pull/546) — Restore the `sandbox` row to the `[orchestrator]` field table
- [#545](https://github.com/defrex/autobuild/pull/545) — Guard discoverRepo against empty rev-parse --git-common-dir stdout
- [#544](https://github.com/defrex/autobuild/pull/544) — Stamp the guest distribution marker with the archive digest (AUT-600)
- [#542](https://github.com/defrex/autobuild/pull/542) — Match excludeProvisioningMarker's empty-stdout error to the fake twin
- [#541](https://github.com/defrex/autobuild/pull/541) — Make the plugin ancestor-walk terminate on relative candidate roots
- [#539](https://github.com/defrex/autobuild/pull/539) — Append distribution archive and manifest to the dispatch trace only
- [#538](https://github.com/defrex/autobuild/pull/538) — Close the turn stream on resumeTurn's missing-approval failure path
- [#537](https://github.com/defrex/autobuild/pull/537) — Pin the corrected AUT-580 plan steps at their code seams
- [#536](https://github.com/defrex/autobuild/pull/536) — Disk-gate plugin resolution so the dispatcher never auto-installs
- [#535](https://github.com/defrex/autobuild/pull/535) — Guard excludeProvisioningMarker against empty git-path stdout
- [#534](https://github.com/defrex/autobuild/pull/534) — Name unresolvable guest plugins in the readiness probe detail
- [#532](https://github.com/defrex/autobuild/pull/532) — Pin the mine filter's repo-identity arms in CLI tests (wait parity)
- [#533](https://github.com/defrex/autobuild/pull/533) — Derive PluginRegistry builtin workspace-providers from canonical list
- [#531](https://github.com/defrex/autobuild/pull/531) — Heal the provisioning-marker exclusion on ensure's early return
- [#530](https://github.com/defrex/autobuild/pull/530) — Add a durable embedded orchestrator over the tool registry (AUT-342)
- [#529](https://github.com/defrex/autobuild/pull/529) — Map sandbox.publish foreign-repo failures to the sandbox-publish code
- [#528](https://github.com/defrex/autobuild/pull/528) — Pin the both-keys builtin-declaration pairing (AUT-572)
- [#526](https://github.com/defrex/autobuild/pull/526) — Add PR-only publication from operator sandboxes via sandbox.publish
- [#527](https://github.com/defrex/autobuild/pull/527) — Verify and align CLI repo-identity comparisons with AUT-567's rule
- [#525](https://github.com/defrex/autobuild/pull/525) — Enforce parity between builtin workspace-provider declaration tables
- [#524](https://github.com/defrex/autobuild/pull/524) — Make repo-scoped stream download membership origin-aware (AUT-567)
- [#522](https://github.com/defrex/autobuild/pull/522) — Pin the schemaless-builtin-needs-configRefusalMessage rule (AUT-565)
- [#521](https://github.com/defrex/autobuild/pull/521) — Count code points in clientNameProblem's 64-character cap
- [#520](https://github.com/defrex/autobuild/pull/520) — Retry PostgreSQL cached-plan invalidation once per statement
- [#519](https://github.com/defrex/autobuild/pull/519) — Give repo-scoped finalized stream artifacts an operator download path
- [#518](https://github.com/defrex/autobuild/pull/518) — Add a prompt-teardown cap to the stream polls twin (AUT-393)
- [#517](https://github.com/defrex/autobuild/pull/517) — Guard the Postgres schema against DDL edits that skip a version bump
- [#516](https://github.com/defrex/autobuild/pull/516) — Pace the SQLite store's held event reads at the event-wait budget
- [#515](https://github.com/defrex/autobuild/pull/515) — Enforce patchedDependencies exclusion from the packed distribution
- [#514](https://github.com/defrex/autobuild/pull/514) — Ship the Vercel Sandbox provider as a plugin alongside the builtin
- [#513](https://github.com/defrex/autobuild/pull/513) — Pin registeredClientName's Better Auth lookup contract in tests
- [#512](https://github.com/defrex/autobuild/pull/512) — Validate the DCR client name shown on the OAuth consent page
- [#511](https://github.com/defrex/autobuild/pull/511) — Move consent page's lookupClientName test seam off the route page
- [#510](https://github.com/defrex/autobuild/pull/510) — Enforce plugin-declared sandbox env names at post-load seams
- [#509](https://github.com/defrex/autobuild/pull/509) — Render the OAuth consent page in the web-dashboard capture
- [#508](https://github.com/defrex/autobuild/pull/508) — Pin workspace-config refusal to the configRefusalMessage condition
- [#507](https://github.com/defrex/autobuild/pull/507) — Pin runGuestReadinessProbe's redaction scope to guestEnvNames
- [#506](https://github.com/defrex/autobuild/pull/506) — Bound the local surfaces' initial repository-journal replays
- [#505](https://github.com/defrex/autobuild/pull/505) — Make getRepoStateEvents anchor probe test MAX(seq) IS NULL explicitly
- [#504](https://github.com/defrex/autobuild/pull/504) — Gate active build listings on one digest read (AUT-488)
- [#503](https://github.com/defrex/autobuild/pull/503) — Move remote workspace-provider behavior behind declarations
- [#502](https://github.com/defrex/autobuild/pull/502) — Consolidate operator query's repoEvents onto the shared AUT-524 read
- [#501](https://github.com/defrex/autobuild/pull/501) — Refresh a guest's installed distribution on every sandbox restart
- [#500](https://github.com/defrex/autobuild/pull/500) — Bound repository-journal reads for stateless repository readers
- [#499](https://github.com/defrex/autobuild/pull/499) — Deepen schema-parity test to column/type and index-attribute parity
- [#498](https://github.com/defrex/autobuild/pull/498) — Update operator-api docs to remote store protocol 3 (AUT-535)
- [#497](https://github.com/defrex/autobuild/pull/497) — Remove dead childDone deferred from AUT-524 frontend pressure test
- [#496](https://github.com/defrex/autobuild/pull/496) — Make the harvest-launch pressure gate's evaluation cost flat
- [#495](https://github.com/defrex/autobuild/pull/495) — Declare the SQLite digest index in local/schema.ts
- [#494](https://github.com/defrex/autobuild/pull/494) — Pin the duplicated execOrThrow helpers’ exit/error semantics with tests
- [#493](https://github.com/defrex/autobuild/pull/493) — Fix wait.ts's post-drain exit-2 comment after AUT-403 (AUT-528)
- [#492](https://github.com/defrex/autobuild/pull/492) — Add finalize-fork cross case for explicit local marker over remote-suggestive name
- [#491](https://github.com/defrex/autobuild/pull/491) — Pin the terminal observation sample's missing-record behavior (AUT-524)
- [#490](https://github.com/defrex/autobuild/pull/490) — Remove console.error('FRAME:', …) debug leftover from dispatch.test.ts
- [#489](https://github.com/defrex/autobuild/pull/489) — Cover getRepoBuildDigests' phase-session authority wrapper in the store tests
- [#488](https://github.com/defrex/autobuild/pull/488) — Pin marker-over-name precedence in the processes tests (AUT-527)
- [#487](https://github.com/defrex/autobuild/pull/487) — Make ab wait's stale store-read-failure help guard wrap-insensitive
- [#486](https://github.com/defrex/autobuild/pull/486) — Move packageAutobuildDistribution into core's distribution-archive
- [#485](https://github.com/defrex/autobuild/pull/485) — Extract the shared remote long-poll runner for ab watch and ab wait
- [#484](https://github.com/defrex/autobuild/pull/484) — Discriminate marker-over-name precedence in dispatcher tests
- [#483](https://github.com/defrex/autobuild/pull/483) — Keep dashboard cost flat as finished builds accumulate (AUT-487)
- [#482](https://github.com/defrex/autobuild/pull/482) — Correct the retention-cap test's documented pinning path
- [#481](https://github.com/defrex/autobuild/pull/481) — State the per-source scope of store-read failure reporting in wait and watch help
- [#480](https://github.com/defrex/autobuild/pull/480) — Record the durable remote marker on workspace.provisioned
- [#479](https://github.com/defrex/autobuild/pull/479) — Strengthen wait.test.ts's interval-spacing assertion
- [#478](https://github.com/defrex/autobuild/pull/478) — Deterministically exercise the tsc-deadline branch via injection
- [#477](https://github.com/defrex/autobuild/pull/477) — Keep the directory-index probe for dotted extensionless specifiers
- [#476](https://github.com/defrex/autobuild/pull/476) — Drop four dead-weight files from the root tarball (AUT-513)
- [#475](https://github.com/defrex/autobuild/pull/475) — Guard publish-contents-check rendered rulings from silent corruption
- [#474](https://github.com/defrex/autobuild/pull/474) — Close the closure walk's latent under-approximations (AUT-510)
- [#473](https://github.com/defrex/autobuild/pull/473) — De-flake the retention-cap test with deterministic completion order
- [#472](https://github.com/defrex/autobuild/pull/472) — Raise the plugin SDK package-surface test's timeout budget
- [#471](https://github.com/defrex/autobuild/pull/471) — Exclude the test-only cli/testkit.ts from the root tarball (AUT-506)
- [#470](https://github.com/defrex/autobuild/pull/470) — Walk provider exports-target closure in publish-imports-check
- [#469](https://github.com/defrex/autobuild/pull/469) — Extend the root tarball's test-file negations (AUT-508)
- [#468](https://github.com/defrex/autobuild/pull/468) — Pause the dashboard now-ticker while the document is hidden
- [#467](https://github.com/defrex/autobuild/pull/467) — Give web capture tooling a package; retire hoisted linker
- [#466](https://github.com/defrex/autobuild/pull/466) — Relax tomlBasicStringLine's raw line-break guard to LF/CRLF only
- [#465](https://github.com/defrex/autobuild/pull/465) — Deny *.spec.tsx in the published tarballs' test-file negation
- [#464](https://github.com/defrex/autobuild/pull/464) — Pin the dashboard refresh's superseded-generation branch with tests
- [#463](https://github.com/defrex/autobuild/pull/463) — Exclude the test-only src/testing helpers from the root tarball (AUT-503)
- [#462](https://github.com/defrex/autobuild/pull/462) — Correct ALWAYS_PACKED_FILE_NAMES doc + constant to actual packer sets
- [#461](https://github.com/defrex/autobuild/pull/461) — Fail collectUnclaimedObservations loudly on a missing eventsByBuild entry
- [#460](https://github.com/defrex/autobuild/pull/460) — Exclude the test-only src/testing/ tree from postgres-store's tarball
- [#459](https://github.com/defrex/autobuild/pull/459) — Broaden AUT-490 tarball test-file negations to .tsx/.spec.ts
- [#458](https://github.com/defrex/autobuild/pull/458) — Guard the workspace's mirrored react pins against drift
- [#457](https://github.com/defrex/autobuild/pull/457) — Skip getOperatorBuild's pinned-config read for null-row builds
- [#456](https://github.com/defrex/autobuild/pull/456) — Rule AUT-490: exclude test files from sub-package tarballs
- [#455](https://github.com/defrex/autobuild/pull/455) — Fix publish-contents-check's duplicated header sentence and describeSurface's LICENSE rendering
- [#454](https://github.com/defrex/autobuild/pull/454) — Serialize the web dashboard's snapshot refreshes
- [#453](https://github.com/defrex/autobuild/pull/453) — Remove the dashboard snapshot's duplicate reads and per-refresh write
- [#452](https://github.com/defrex/autobuild/pull/452) — Rule the store-service scan's subtree collection deliberate (AUT-456)
- [#451](https://github.com/defrex/autobuild/pull/451) — Retire the bunfig.toml hoisted-linker override
- [#450](https://github.com/defrex/autobuild/pull/450) — Seed normalized https origins in web-dashboard-dev's devEnv
- [#449](https://github.com/defrex/autobuild/pull/449) — Make tomlBasicStringLine a general TOML basic-string renderer
- [#448](https://github.com/defrex/autobuild/pull/448) — Make evictFinishedBeyondCap's retention order stamp-independent
- [#447](https://github.com/defrex/autobuild/pull/447) — Pin collectSpecifiers' JS fileName mapping; fix guard example (AUT-484)
- [#446](https://github.com/defrex/autobuild/pull/446) — Guard every publishable workspace manifest's packed contents (AUT-481)
- [#445](https://github.com/defrex/autobuild/pull/445) — Fix skill-docs-asset-check's inline-code mention recognition
- [#444](https://github.com/defrex/autobuild/pull/444) — Widen the published-imports guard beyond .ts/.tsx packed files
- [#443](https://github.com/defrex/autobuild/pull/443) — Reject releases below a dependent's declared peer floor (AUT-480)
- [#442](https://github.com/defrex/autobuild/pull/442) — Declare an explicit files allowlist for postgres-store (AUT-473)
- [#441](https://github.com/defrex/autobuild/pull/441) — End bin-mode-check's success message with a newline
- [#439](https://github.com/defrex/autobuild/pull/439) — Widen the rule-on-docs AC3 sweep's include patterns to *.ts
- [#438](https://github.com/defrex/autobuild/pull/438) — Resolve the @defrex/autobuild@0.8.0 npm export skew (AUT-476)
- [#440](https://github.com/defrex/autobuild/pull/440) — Guard repo-local skill docs' asset refs; fix vendored-scope comment
- [#436](https://github.com/defrex/autobuild/pull/436) — Pin comment-interleaved require/import positions in boundary tests
- [#437](https://github.com/defrex/autobuild/pull/437) — End publish-contents-check's success message with a newline
- [#435](https://github.com/defrex/autobuild/pull/435) — Extend Pi version cross-check to every install-literal pin
- [#434](https://github.com/defrex/autobuild/pull/434) — State docs-asset-check's shipped-docs-only document scope ruling
- [#433](https://github.com/defrex/autobuild/pull/433) — Restrict the hosted-store-service npm tarball to src/ and README
- [#432](https://github.com/defrex/autobuild/pull/432) — Add --no-install to vercel-builds bunx preflight
- [#430](https://github.com/defrex/autobuild/pull/430) — Pin setup.md parity and doc Pi version against autobuild.toml
- [#429](https://github.com/defrex/autobuild/pull/429) — Make the vercel-builds skill's vercel CLI independent of bunfig.toml
- [#428](https://github.com/defrex/autobuild/pull/428) — Document comment-interleaved argument positions in the boundary guard
- [#427](https://github.com/defrex/autobuild/pull/427) — Derive the doc preflight pin from autobuild.toml's runtimeProvisioning.pi
- [#426](https://github.com/defrex/autobuild/pull/426) — Move the operator web app into the hosted store service package
- [#424](https://github.com/defrex/autobuild/pull/424) — Complete the boundary-guard coverage statement's widening list
- [#423](https://github.com/defrex/autobuild/pull/423) — Align Pi provisioning examples and pins with delivered commands
- [#425](https://github.com/defrex/autobuild/pull/425) — Deduplicate type-only-import rationale comment in boundary test
- [#422](https://github.com/defrex/autobuild/pull/422) — Enumerate all worktree-dirty triggers in the provenance docs
- [#420](https://github.com/defrex/autobuild/pull/420) — Collect only specifier-position literals in the boundary guard
- [#421](https://github.com/defrex/autobuild/pull/421) — Harden vercel-consumer-config test against catalog drift
- [#419](https://github.com/defrex/autobuild/pull/419) — Rule on the type-only-import divergence between boundary scanners
- [#418](https://github.com/defrex/autobuild/pull/418) — Make the cumulative-latency scenario-deadline test jitter-tolerant
- [#415](https://github.com/defrex/autobuild/pull/415) — Stop the package-boundary lint flagging import text in comments
- [#416](https://github.com/defrex/autobuild/pull/416) — Anchor the dispatcher dependency filter to the exact package name
- [#412](https://github.com/defrex/autobuild/pull/412) — Remove unused deploymentSectionsEqual and DEPLOYMENT_OWNED_CONFIG_PATHS
- [#417](https://github.com/defrex/autobuild/pull/417) — Document checkout-mode worktree-dirty provenance in ownership docs
- [#414](https://github.com/defrex/autobuild/pull/414) — Record honest pipeline-source provenance for dirty checkout worktrees
- [#411](https://github.com/defrex/autobuild/pull/411) — Reject per-build auto-merge consent while a discard is in flight
- [#413](https://github.com/defrex/autobuild/pull/413) — Anchor the dispatcher package specifier in the boundary scan
- [#409](https://github.com/defrex/autobuild/pull/409) — Harden store-service boundary scan against recorded evasion forms
- [#408](https://github.com/defrex/autobuild/pull/408) — Extract the consent page's named/unnamed paragraph copy into one site
- [#407](https://github.com/defrex/autobuild/pull/407) — Exclude discard-in-flight builds from auto-merge default eligibility
- [#406](https://github.com/defrex/autobuild/pull/406) — Stop seedHappyBuild from appending a duplicate verify.started event
- [#405](https://github.com/defrex/autobuild/pull/405) — Include git diff output in finalize-preflight dirty-worktree failure records
- [#402](https://github.com/defrex/autobuild/pull/402) — Widen store-service boundary scan to template-literal dynamic imports
- [#401](https://github.com/defrex/autobuild/pull/401) — Stop dispatcher scan reporting import text in comments or strings
- [#400](https://github.com/defrex/autobuild/pull/400) — Re-anchor the packed-install retry cooldown per lag window
- [#399](https://github.com/defrex/autobuild/pull/399) — Verify worktree exec bits in bin-mode-check; add PackageManifest.bin
- [#398](https://github.com/defrex/autobuild/pull/398) — Fix three distribution-packing tests failing on registry lag
- [#396](https://github.com/defrex/autobuild/pull/396) — Prevent bin.ts mode flips from failing the finalize preflight
- [#395](https://github.com/defrex/autobuild/pull/395) — Declare @defrex/autobuild-postgres-store as root devDependency
- [#394](https://github.com/defrex/autobuild/pull/394) — Correct /testing attribution in core-floor test comment
- [#393](https://github.com/defrex/autobuild/pull/393) — Harden store-service boundary scan to all dispatcher import forms
- [#392](https://github.com/defrex/autobuild/pull/392) — Add a committed package-boundary check for cross-package src test imports
- [#391](https://github.com/defrex/autobuild/pull/391) — Migrate tools/ scripts onto postgres-store public subpath exports
- [#390](https://github.com/defrex/autobuild/pull/390) — Raise hosted-dispatcher's peer floor for @defrex/autobuild to >=0.9.0
- [#431](https://github.com/defrex/autobuild/pull/431) — Raise hosted-dispatcher's peer floor for @defrex/autobuild to >=0.9.0 so dispatcher + hosted-store-service cannot install against a core missing the /operator, /hosted-tickets, and /testing subpaths (AUT-431)
- [#389](https://github.com/defrex/autobuild/pull/389) — Show pinned pipeline source and config rev on web build detail
- [#388](https://github.com/defrex/autobuild/pull/388) — Expose postgres-store schema/store subpath exports and use them in hosted-store-service tests
- [#387](https://github.com/defrex/autobuild/pull/387) — Restore client-only over-the-wire coverage for core's remote clients
- [#386](https://github.com/defrex/autobuild/pull/386) — Reconcile peer-dependency floors left by the hosted-store extraction
- [#385](https://github.com/defrex/autobuild/pull/385) — Migrate hosted-dispatcher integration test to core public subpaths
- [#384](https://github.com/defrex/autobuild/pull/384) — Pin each build's pipeline config to its own branch (AUT-390)
- [#383](https://github.com/defrex/autobuild/pull/383) — Move the hosted store, operator, and ticket servers out of core
- [#382](https://github.com/defrex/autobuild/pull/382) — Align docs with the @defrex/autobuild-hosted-dispatcher package split
- [#380](https://github.com/defrex/autobuild/pull/380) — Split the hosted dispatcher into @defrex/autobuild-hosted-dispatcher
- [#379](https://github.com/defrex/autobuild/pull/379) — Fix the MCP plugin's metadata typing gap; drop the workaround
- [#378](https://github.com/defrex/autobuild/pull/378) — Make `ab wait` long-poll on remote stores (AUT-368)

## v0.8.0 — 2026-09-16

This release moves the Autobuild CLI onto npm as the scoped package @defrex/autobuild, with web dependencies split out of core and extensions now resolved from the installation itself. The ab upgrade command and guest tarballs are sourced from the registry, and each release ends with a bun publish step. Existing installs that came from GitHub migrate once by removing the old global package and adding @defrex/autobuild in its place.

- [#377](https://github.com/defrex/autobuild/pull/377) — Distribute the CLI as `@defrex/autobuild` on npm: scoped package names, web dependencies out of core, extensions resolved from the installation, registry-based `ab upgrade`, registry guest tarballs, and `bun publish` at the end of a release. Existing `github:` installs migrate once with `bun remove -g autobuild && bun add -g @defrex/autobuild`.

## v0.7.0 — 2026-09-16

This release moves Autobuild off the developer's machine: builds now run in Vercel Sandbox with configured runtime provisioning, failure-safe recovery, and cleanup, while a hosted dispatcher runs on a per-minute cron with per-repository forge credentials, sandboxed harvest, and a serverless PostgreSQL store behind an authenticated hosted service. The core was restructured into a Bun workspace with a new BuildStore stream primitive, operator sessions, and every build session streamed as AI SDK UI message parts, which power a live read-only session view and the new ab watch and ab wait commands. An agent tool registry is exposed over MCP both on stdio and as a hosted endpoint secured with Better Auth OAuth, backed by per-operator credential-free sandboxes. The web dashboard gained authenticated hosting, a versioned operator control API, and a round of design refinements, and the auto-merge gate now handles unknown, dirty, and unprotected-branch states correctly.

- [#375](https://github.com/defrex/autobuild/pull/375) — Give EVENT_WAIT_POLL_MS a single canonical definition by importing the core constant in the Postgres store
- [#374](https://github.com/defrex/autobuild/pull/374) — Tolerate scheduler jitter in remote teardown poll-count assertion
- [#373](https://github.com/defrex/autobuild/pull/373) — Pace memory store's held event reads at the event-wait budget
- [#372](https://github.com/defrex/autobuild/pull/372) — Parse stream-read wait strictly with the §9 digits grammar
- [#371](https://github.com/defrex/autobuild/pull/371) — De-time the subscribe/held-read delivery tests
- [#370](https://github.com/defrex/autobuild/pull/370) — Fix the advertised MCP jwks_uri: point both metadata documents at /api/auth/jwks
- [#369](https://github.com/defrex/autobuild/pull/369) — Parse session-event wait strictly and clamp to the hosted ceiling
- [#368](https://github.com/defrex/autobuild/pull/368) — Plumb an AbortSignal through held BuildStore reads (AUT-380)
- [#367](https://github.com/defrex/autobuild/pull/367) — Poll held Postgres session-event reads at the one-second budget
- [#366](https://github.com/defrex/autobuild/pull/366) — Persist oauthApplication.authenticationScheme on Postgres DCR (v3)
- [#365](https://github.com/defrex/autobuild/pull/365) — State the Postgres held-read append-to-wake bound as nominal
- [#363](https://github.com/defrex/autobuild/pull/363) — Evict finished detached sandbox commands from git-worktree tracking
- [#362](https://github.com/defrex/autobuild/pull/362) — Fix stale mcp.test.ts title claiming GET 405 instead of pinned SSE 200
- [#360](https://github.com/defrex/autobuild/pull/360) — Add ab wait — block until a build reaches a condition (AUT-333)
- [#361](https://github.com/defrex/autobuild/pull/361) — Close stale-provider sandbox trails with an unconfirmed release at idle settlement
- [#359](https://github.com/defrex/autobuild/pull/359) — Correct the hosted MCP endpoint header comment: stateless GET serves SSE 200, not 405
- [#358](https://github.com/defrex/autobuild/pull/358) — Wire the hosted live suites into the test-postgres step
- [#357](https://github.com/defrex/autobuild/pull/357) — Add a bounded wait to the remote build-event reads
- [#356](https://github.com/defrex/autobuild/pull/356) — Add per-operator credential-free sandboxes behind registry tools
- [#355](https://github.com/defrex/autobuild/pull/355) — Serve the tool registry over hosted MCP with Better Auth OAuth
- [#354](https://github.com/defrex/autobuild/pull/354) — Add a read-only session view that streams live dispatch sessions (AUT-337)
- [#353](https://github.com/defrex/autobuild/pull/353) — Run the TicketSource live suite in the CI live-Postgres step
- [#351](https://github.com/defrex/autobuild/pull/351) — Make the via-attribution contract transport-aware
- [#350](https://github.com/defrex/autobuild/pull/350) — Wire live Postgres store suites into CI via always-on verify step
- [#349](https://github.com/defrex/autobuild/pull/349) — Stream harvest sessions and harvest runners as AI SDK UI message parts
- [#348](https://github.com/defrex/autobuild/pull/348) — Reword stale streaming denials in operator-api.md
- [#347](https://github.com/defrex/autobuild/pull/347) — Record auto-merge deferral observations only for human-actionable deferrals
- [#346](https://github.com/defrex/autobuild/pull/346) — Document the session-event read surface in SPEC (§7.1.1)
- [#345](https://github.com/defrex/autobuild/pull/345) — Pin the listStreams same-timestamp tiebreak across stores
- [#344](https://github.com/defrex/autobuild/pull/344) — Document the 30-second read-wait clamp in SPEC §7.6
- [#342](https://github.com/defrex/autobuild/pull/342) — Persist repoOrigin in PostgresBuildStore.createBuild (schema v5)
- [#341](https://github.com/defrex/autobuild/pull/341) — Document the appendStreamParts rejection precedence divergence
- [#340](https://github.com/defrex/autobuild/pull/340) — Guarantee a git identity for finalize commits
- [#338](https://github.com/defrex/autobuild/pull/338) — Add `ab watch`: read-only event streaming with a resumable cursor
- [#339](https://github.com/defrex/autobuild/pull/339) — Pin the listSessions same-millisecond tiebreak across stores
- [#337](https://github.com/defrex/autobuild/pull/337) — Land the ab-implement ground-rules rewording in the canonical skill
- [#336](https://github.com/defrex/autobuild/pull/336) — State close idempotence and the append error surface in SPEC §7.6 (AUT-354)
- [#334](https://github.com/defrex/autobuild/pull/334) — Read the build-owned config from the store in ab build status
- [#333](https://github.com/defrex/autobuild/pull/333) — Stream every local build session as AI SDK UI message parts
- [#332](https://github.com/defrex/autobuild/pull/332) — Add the agent tool registry and ab mcp over stdio
- [#331](https://github.com/defrex/autobuild/pull/331) — Reword phase-session authority errors to phase-session terminology
- [#330](https://github.com/defrex/autobuild/pull/330) — State the stream close/append interleaving guarantee in SPEC §7.6
- [#329](https://github.com/defrex/autobuild/pull/329) — Serialize stream close against append to stop silent chunk loss
- [#328](https://github.com/defrex/autobuild/pull/328) — Rename the phase-session store wrapper to deconflict from operator sessions
- [#327](https://github.com/defrex/autobuild/pull/327) — Add operator sessions as a third store resource with via attribution
- [#326](https://github.com/defrex/autobuild/pull/326) — Add a stream primitive to the BuildStore finalizing into artifacts
- [#325](https://github.com/defrex/autobuild/pull/325) — Classify DIRTY mergeable_state as merge conflicts in auto-merge gate
- [#324](https://github.com/defrex/autobuild/pull/324) — Route a bundled deployment's missing archive to a legible, correctly-routed failure
- [#323](https://github.com/defrex/autobuild/pull/323) — Journal every dispatcher invocation under one synthesized run id
- [#322](https://github.com/defrex/autobuild/pull/322) — Treat UNKNOWN mergeable_state as transient in the auto-merge gate
- [#321](https://github.com/defrex/autobuild/pull/321) — Record publication loss durably before any workspace release
- [#320](https://github.com/defrex/autobuild/pull/320) — Guarantee the hosted deployment ships the packed bun distribution
- [#319](https://github.com/defrex/autobuild/pull/319) — Compose the guest harvest ticket source like a local harvest
- [#318](https://github.com/defrex/autobuild/pull/318) — Correct the drainInFlight comment on hosted-harvest draining
- [#317](https://github.com/defrex/autobuild/pull/317) — Validate hosted dispatcher cutover end-to-end and attach AUT-304 acceptance evidence
- [#315](https://github.com/defrex/autobuild/pull/315) — Run harvest in a disposable sandbox on hosted dispatchers
- [#314](https://github.com/defrex/autobuild/pull/314) — Prove auto-merge gate presence from the mechanism actually in effect
- [#313](https://github.com/defrex/autobuild/pull/313) — Enforce event validation before prune in all store implementations
- [#312](https://github.com/defrex/autobuild/pull/312) — Drop duplicate idempotent updatedAt writes in the SQLite deposit path
- [#311](https://github.com/defrex/autobuild/pull/311) — Bound dispatcher run/config artifacts with a retention policy
- [#310](https://github.com/defrex/autobuild/pull/310) — Host the dispatcher: add per-minute cron and rewrite the runbook
- [#309](https://github.com/defrex/autobuild/pull/309) — Make the cron invocation bound exact: fix timer race and overrun
- [#308](https://github.com/defrex/autobuild/pull/308) — Support per-repository forge credentials in the hosted dispatcher
- [#303](https://github.com/defrex/autobuild/pull/303) — Let ambient build status succeed from a differently located checkout
- [#291](https://github.com/defrex/autobuild/pull/291) — Run this repository's builds in Vercel Sandbox
- [#289](https://github.com/defrex/autobuild/pull/289) — Prove runtime provisioning diagnostics redact secrets
- [#288](https://github.com/defrex/autobuild/pull/288) — Validate runtime remediation keys as TOML
- [#287](https://github.com/defrex/autobuild/pull/287) — Provision configured runtimes in Vercel sandboxes
- [#285](https://github.com/defrex/autobuild/pull/285) — Backfill Vercel provisioning seam coverage
- [#284](https://github.com/defrex/autobuild/pull/284) — Correct Vercel command-output contract documentation
- [#283](https://github.com/defrex/autobuild/pull/283) — Add repository-configured Vercel sandbox provisioning
- [#282](https://github.com/defrex/autobuild/pull/282) — Make local store validation non-mutating
- [#281](https://github.com/defrex/autobuild/pull/281) — Exercise the fresh Vercel sandbox lifecycle live
- [#280](https://github.com/defrex/autobuild/pull/280) — Cover setup preflight safety rejections
- [#279](https://github.com/defrex/autobuild/pull/279) — Refresh infrastructure escalation deduplication
- [#278](https://github.com/defrex/autobuild/pull/278) — Unify infrastructure failure-budget accounting
- [#277](https://github.com/defrex/autobuild/pull/277) — Recover and clean up Vercel sandbox builds
- [#276](https://github.com/defrex/autobuild/pull/276) — Reject non-canonical Vercel Sandbox image digests
- [#275](https://github.com/defrex/autobuild/pull/275) — Add Vercel setup readiness validation
- [#274](https://github.com/defrex/autobuild/pull/274) — Guarantee Bun availability in Vercel sandboxes
- [#273](https://github.com/defrex/autobuild/pull/273) — Protect build-row child interactions
- [#272](https://github.com/defrex/autobuild/pull/272) — Make Vercel sandbox provisioning failure-safe
- [#271](https://github.com/defrex/autobuild/pull/271) — Run Autobuild builds in Vercel Sandbox
- [#270](https://github.com/defrex/autobuild/pull/270) — Move build actions below progress and add direct controls
- [#269](https://github.com/defrex/autobuild/pull/269) — Make blocked-build answer mode exclusive
- [#268](https://github.com/defrex/autobuild/pull/268) — Unify dashboard build controls
- [#267](https://github.com/defrex/autobuild/pull/267) — Remove the Fastext footer from Builds
- [#266](https://github.com/defrex/autobuild/pull/266) — Add target-aware controls to dashboard rows
- [#265](https://github.com/defrex/autobuild/pull/265) — Route blocked web RESUME into the answer step
- [#264](https://github.com/defrex/autobuild/pull/264) — Scope design consistency checks to named rules
- [#263](https://github.com/defrex/autobuild/pull/263) — Remove ticket management from the web dashboard
- [#262](https://github.com/defrex/autobuild/pull/262) — Protect CLI ticket defaults from operator queue changes
- [#261](https://github.com/defrex/autobuild/pull/261) — Turn Tickets into a configured triage desk
- [#260](https://github.com/defrex/autobuild/pull/260) — Document disabled and held state emphasis exceptions
- [#259](https://github.com/defrex/autobuild/pull/259) — Replace filled dashboard controls with outline buttons
- [#258](https://github.com/defrex/autobuild/pull/258) — Hide repository selector when there is no choice
- [#257](https://github.com/defrex/autobuild/pull/257) — Render mastheads at natural monospace proportions
- [#256](https://github.com/defrex/autobuild/pull/256) — Stabilize the dashboard shell during loading
- [#255](https://github.com/defrex/autobuild/pull/255) — Tone down the web dashboard palette
- [#254](https://github.com/defrex/autobuild/pull/254) — Preview the build lane cursor on pointer hover
- [#252](https://github.com/defrex/autobuild/pull/252) — Prevent phase scratch from entering published commits
- [#251](https://github.com/defrex/autobuild/pull/251) — Add ticket queue grooming to the web dashboard
- [#250](https://github.com/defrex/autobuild/pull/250) — Add authenticated hosted web dashboard
- [#249](https://github.com/defrex/autobuild/pull/249) — Preserve harvest no-action frontend report
- [#248](https://github.com/defrex/autobuild/pull/248) — Validate artifact revision queries strictly
- [#247](https://github.com/defrex/autobuild/pull/247) — Harden hosted store routing and error responses
- [#246](https://github.com/defrex/autobuild/pull/246) — Reject claims for terminal tickets
- [#245](https://github.com/defrex/autobuild/pull/245) — Expose a versioned operator control API
- [#244](https://github.com/defrex/autobuild/pull/244) — Recover hosted store initialization after transient failures
- [#243](https://github.com/defrex/autobuild/pull/243) — Host ticket sources behind the hosted service
- [#242](https://github.com/defrex/autobuild/pull/242) — Ship the hosted remote store service
- [#241](https://github.com/defrex/autobuild/pull/241) — Make PostgreSQL first-row creation concurrency-safe
- [#240](https://github.com/defrex/autobuild/pull/240) — Align PostgreSQL migrations and blob uploads with release contracts
- [#239](https://github.com/defrex/autobuild/pull/239) — Add serverless PostgreSQL and network blob storage
- [#238](https://github.com/defrex/autobuild/pull/238) — Keep plugin SDK tests compatible with isolated installs
- [#237](https://github.com/defrex/autobuild/pull/237) — Document the Bun workspace migration
- [#236](https://github.com/defrex/autobuild/pull/236) — Move Autobuild's core implementation into the private `packages/core` Bun workspace while retaining the root package as the compatibility distribution
- Bump the Postgres BuildStore schema to v6 so a deployed v5 database migrates
- Let a bundled hosted dispatcher provision sandboxes
- Authenticate hosted sandbox calls with the request's OIDC token
- Log every hosted dispatcher invocation to the runtime logs
- Resolve the distribution root without import.meta.dir
- Recognize GitHub's unprotected-branch response in the auto-merge gate probe
- Delete a Vercel sandbox even when its stop call times out
- List Vercel Sandbox snapshots with the API's maximum page size
- Survive interrupted wait long-polls on Vercel Sandbox executions
- Launch a build through the runtime that owns its workspace
- Reap and release workspaces only through their owning provider
- Locate the Vercel sandbox checkout through the session cwd
- Document safe staging for tickets with blockers
- Run the database migration inside the hosted deploy build
- Accept DATABASE_URL and make the hosted service deployable on Vercel

## v0.6.0 — 2026-08-28

This release strengthens role configuration by adding freeform CLI arguments to roles, making Claude one-shot arguments CLI-compatible, and rejecting bare prompt terminators in Claude and Codex role args. Pi integration now uses the operator's local pi install, rejects models absent from the local catalog, and gains fuller coverage of package gating, session isolation, and catalog failure diagnostics. Build execution is more resilient, with abandoned sessions reclaimed when runners attach, descendant processes reaped after every build-child exit, wall-clock budgets bounding phase agent sessions, transcript recovery after terminal turn errors, and policy-blocked builds staying parked across dispatch restarts. Dashboards were also refined to show only failures and warnings on dispatcher views, and durable build progress moved into the status surfaces.

- [#235](https://github.com/defrex/autobuild/pull/235) — Reject bare prompt terminators in Claude and Codex role args
- [#234](https://github.com/defrex/autobuild/pull/234) — Make Claude one-shot arguments CLI-compatible
- [#233](https://github.com/defrex/autobuild/pull/233) — Cover Pi model catalog command failure diagnostics
- [#232](https://github.com/defrex/autobuild/pull/232) — Add freeform CLI arguments to roles
- [#231](https://github.com/defrex/autobuild/pull/231) — Complete Pi package gating and session isolation coverage
- [#230](https://github.com/defrex/autobuild/pull/230) — Cover dispatcher one-shot snapshots
- [#229](https://github.com/defrex/autobuild/pull/229) — Reject Pi models absent from the local catalog
- [#228](https://github.com/defrex/autobuild/pull/228) — Restore the dashboard top/body separator
- [#227](https://github.com/defrex/autobuild/pull/227) — Show only failures and warnings on dispatcher dashboards
- [#226](https://github.com/defrex/autobuild/pull/226) — Use the operator's local pi install
- [#225](https://github.com/defrex/autobuild/pull/225) — Inherit repository identity for local Git landings
- [#224](https://github.com/defrex/autobuild/pull/224) — Remove durable progress from dashboard rows
- [#223](https://github.com/defrex/autobuild/pull/223) — Add per-build review round ceilings
- [#222](https://github.com/defrex/autobuild/pull/222) — Keep policy-blocked builds parked across dispatch restarts
- [#221](https://github.com/defrex/autobuild/pull/221) — Make phase-failure budget resets semantic
- [#220](https://github.com/defrex/autobuild/pull/220) — Make reclaimed-message reveal geometry explicit
- [#219](https://github.com/defrex/autobuild/pull/219) — Harden descendant fast-path timing coverage
- [#218](https://github.com/defrex/autobuild/pull/218) — Reclaim abandoned sessions when runners attach
- [#217](https://github.com/defrex/autobuild/pull/217) — Classify reconcile policy escalations by durable cause
- [#216](https://github.com/defrex/autobuild/pull/216) — Reap descendants after every build-child exit
- [#215](https://github.com/defrex/autobuild/pull/215) — Keep phase turns bounded after operator abort
- [#214](https://github.com/defrex/autobuild/pull/214) — Recover transcripts after terminal turn errors
- [#213](https://github.com/defrex/autobuild/pull/213) — Reap build descendant processes
- [#212](https://github.com/defrex/autobuild/pull/212) — Bound phase agent sessions with wall-clock budgets
- [#211](https://github.com/defrex/autobuild/pull/211) — Expose durable build progress in status surfaces
- [#209](https://github.com/defrex/autobuild/pull/209) — Scope phase-invoked read commands to ambient identity
- [#208](https://github.com/defrex/autobuild/pull/208) — Keep reconcile policy causes distinct
- [#207](https://github.com/defrex/autobuild/pull/207) — Add JSON output to ticket mutators

## v0.5.0 — 2026-08-04

This release moves build execution into supervised, isolated processes, separating the dispatch dashboard from kernel work so the frontend stays responsive under load while preserving observation pressure and handling shutdown, cleanup failures, and stale abort confirmations safely. Harvest and dispatch accounting were hardened as well: tickets are withheld while a Harvest is being created, counters survive tick publication failures, and dispatch accounting now reflects settled Harvest results. Reconcile budgets became progress-aware, local phase stores are scoped to the ambient session identity, and the README headline now leads with the happy path.

- [#206](https://github.com/defrex/autobuild/pull/206) — Isolate each build in a supervised process
- [#205](https://github.com/defrex/autobuild/pull/205) — Scope local phase stores to ambient session identity
- [#204](https://github.com/defrex/autobuild/pull/204) — Make reconcile budgets progress-aware
- [#203](https://github.com/defrex/autobuild/pull/203) — Withhold tickets during in-flight Harvest creation
- [#202](https://github.com/defrex/autobuild/pull/202) — Retain Harvest counters after tick publication failures
- [#201](https://github.com/defrex/autobuild/pull/201) — Fail dispatch frontend on cleanup exit errors
- [#200](https://github.com/defrex/autobuild/pull/200) — Align dispatch accounting with settled Harvest results
- [#199](https://github.com/defrex/autobuild/pull/199) — Preserve observation pressure in the isolated frontend
- [#198](https://github.com/defrex/autobuild/pull/198) — Make dispatch shutdown child-safe
- [#197](https://github.com/defrex/autobuild/pull/197) — Reject stale abort confirmations in isolated dispatch frontend
- [#196](https://github.com/defrex/autobuild/pull/196) — Show the happy path in the README headline
- [#195](https://github.com/defrex/autobuild/pull/195) — Isolate the dispatch dashboard from kernel work

## v0.4.0 — 2026-08-03

- [#194](https://github.com/defrex/autobuild/pull/194) — Notify interactive dispatchers about available upgrades
- [#193](https://github.com/defrex/autobuild/pull/193) — Accept `ab update` as an alias for `ab upgrade`
- [#192](https://github.com/defrex/autobuild/pull/192) — Pin live-config rejection episode resets
- [#191](https://github.com/defrex/autobuild/pull/191) — Honor stop controls before workspace setup
- [#190](https://github.com/defrex/autobuild/pull/190) — Restore split indexes after failed upgrade commits
- [#189](https://github.com/defrex/autobuild/pull/189) — Retain live config across source-file deletion
- [#188](https://github.com/defrex/autobuild/pull/188) — Simplify dashboard observation reporting
- [#187](https://github.com/defrex/autobuild/pull/187) — Suppress unsafe cross-version upgrade commits
- [#186](https://github.com/defrex/autobuild/pull/186) — Preserve foreign discovery symlinks during skill retirement
- [#185](https://github.com/defrex/autobuild/pull/185) — Restore index after failed upgrade commits
- [#184](https://github.com/defrex/autobuild/pull/184) — Report accurate recovery for merged or closed PRs
- [#183](https://github.com/defrex/autobuild/pull/183) — Point bounce guidance at the installed spec standard
- [#182](https://github.com/defrex/autobuild/pull/182) — Make `ab upgrade` commit its owned changes
- [#181](https://github.com/defrex/autobuild/pull/181) — Deduplicate policy exhaustion by source and target
- [#180](https://github.com/defrex/autobuild/pull/180) — Hot-reload dispatcher configuration
- [#179](https://github.com/defrex/autobuild/pull/179) — Align dashboard Unicode geometry contracts
- [#178](https://github.com/defrex/autobuild/pull/178) — Correct plugin resolution root guidance
- [#177](https://github.com/defrex/autobuild/pull/177) — Add provider alternates for agent roles
- [#176](https://github.com/defrex/autobuild/pull/176) — Guard runtime registry lookups against inherited properties
- [#175](https://github.com/defrex/autobuild/pull/175) — Make retired-skill reports match discovery state
- [#174](https://github.com/defrex/autobuild/pull/174) — Trigger observation harvest on repository drift
- [#173](https://github.com/defrex/autobuild/pull/173) — Render dashboard Unicode by terminal cells
- [#172](https://github.com/defrex/autobuild/pull/172) — Hold every vendored skill mirror to its canonical form
- [#171](https://github.com/defrex/autobuild/pull/171) — Clamp dashboard detail scrolling to resume panels
- [#170](https://github.com/defrex/autobuild/pull/170) — Reveal newly raised dashboard feedback in detail views
- [#168](https://github.com/defrex/autobuild/pull/168) — Block harvest proposals on unresolved origin tickets
- [#167](https://github.com/defrex/autobuild/pull/167) — Keep terminal dashboard status dominant
- [#166](https://github.com/defrex/autobuild/pull/166) — Use dashboard content width for transcript scrolling
- [#165](https://github.com/defrex/autobuild/pull/165) — Correct the dashboard warning preview comment
- [#164](https://github.com/defrex/autobuild/pull/164) — Show repository pauses in the dispatch dashboard
- [#163](https://github.com/defrex/autobuild/pull/163) — Add sessionless repository settings status
- [#162](https://github.com/defrex/autobuild/pull/162) — Preview long dashboard messages
- [#161](https://github.com/defrex/autobuild/pull/161) — Prevent superseded guidance from replaying
- [#160](https://github.com/defrex/autobuild/pull/160) — Restore dashboard terminal modes after abnormal exits
- [#159](https://github.com/defrex/autobuild/pull/159) — Keep escalation guidance durable until session launch
- [#158](https://github.com/defrex/autobuild/pull/158) — Make pending abort intent dominate bulk pause
- [#157](https://github.com/defrex/autobuild/pull/157) — Carry harvest prerequisites into ticket dependencies
- [#156](https://github.com/defrex/autobuild/pull/156) — Show abort progress through dashboard cleanup
- [#155](https://github.com/defrex/autobuild/pull/155) — Add operator paths for escalation resolutions
- [#154](https://github.com/defrex/autobuild/pull/154) — Preserve union detail in validation renderers
- [#153](https://github.com/defrex/autobuild/pull/153) — Teach dashboard verification to consume escalation guidance
- [#152](https://github.com/defrex/autobuild/pull/152) — Document workspace config as an open map
- [#151](https://github.com/defrex/autobuild/pull/151) — Route verifier escalation guidance back to its step
- [#150](https://github.com/defrex/autobuild/pull/150) — Document human guidance delivery to receiving phases
- [#149](https://github.com/defrex/autobuild/pull/149) — Generate the README headline from dashboard capture
- [#148](https://github.com/defrex/autobuild/pull/148) — Negotiate Kitty keyboard input for the dashboard
- [#147](https://github.com/defrex/autobuild/pull/147) — Route read-only build queries through the store seam
- [#146](https://github.com/defrex/autobuild/pull/146) — Give plan reviewers a concrete finding bar
- [#145](https://github.com/defrex/autobuild/pull/145) — Stop the open-map entry boundary from narrowing what validation said
- [#144](https://github.com/defrex/autobuild/pull/144) — Preserve every adapter name a plugin manifest declares
- [#143](https://github.com/defrex/autobuild/pull/143) — Hold queued builds while the repository is paused
- [#142](https://github.com/defrex/autobuild/pull/142) — Delete the orphaned headline asset and check for new ones
- [#141](https://github.com/defrex/autobuild/pull/141) — Preserve every declared key in the plugin workspace config table
- [#140](https://github.com/defrex/autobuild/pull/140) — Re-sync this repo's vendored ab-guide and guard it against drift
- [#139](https://github.com/defrex/autobuild/pull/139) — Quiesce and restart a repository from a sessionless command
- [#138](https://github.com/defrex/autobuild/pull/138) — Hold the harvest reviewer to the persistence rule
- Add `[tickets].proposalState`, the state observation harvest files proposals into — the triage state by default, and the one supported way to waive the human grooming gate
- [#137](https://github.com/defrex/autobuild/pull/137) — Calibrate review severity against the spec, not against certainty
- [#136](https://github.com/defrex/autobuild/pull/136) — Narrow `persists` marking to a surviving disagreement
- [#135](https://github.com/defrex/autobuild/pull/135) — Route agent verify steps by step name, warn on unconsumed role keys
- [#134](https://github.com/defrex/autobuild/pull/134) — Replace the one-line resume field with a multi-line composer panel
- [#133](https://github.com/defrex/autobuild/pull/133) — Add pause-all and resume-all to the dispatch dashboard top row
- [#132](https://github.com/defrex/autobuild/pull/132) — Spell Autobuild as one word everywhere the repository controls
- [#131](https://github.com/defrex/autobuild/pull/131) — Show the Enter affordance in the list-view build legend

## v0.3.0 — 2026-07-30

This release broadens where Autobuild can run: a builtin Codex CLI agent runtime joins Claude, an offline local-git forge removes the hard dependency on a hosted provider, and ab init is now agent-driven and stack-neutral, with the default agent runtime required explicitly rather than silently falling back to Claude. The dispatch dashboard gains build drill-down, explicit pause and resume controls, documented pressure counters, and complete cleanup on abort. Reliability work contains janitor failures to a single build, recovers interrupted dispatches, limits setup retries while surfacing durable failures, explains why a merge is waiting, and permits safe local merges into dirty checkouts. Rounding it out, vendored skills are now self-contained, skill upgrades show cancellable progress, the default review-round limit rises from four to six, and managed dev-server support has been removed.

- [#130](https://github.com/defrex/autobuild/pull/130) — Raise the default review-round limit from four to six
- [#129](https://github.com/defrex/autobuild/pull/129) — Make dashboard pause and resume controls explicit
- [#128](https://github.com/defrex/autobuild/pull/128) — Make vendored skills self-contained
- [#127](https://github.com/defrex/autobuild/pull/127) — Add complete dashboard abort cleanup
- [#126](https://github.com/defrex/autobuild/pull/126) — Show cancellable progress during skill upgrades
- [#125](https://github.com/defrex/autobuild/pull/125) — Exercise Codex slug naming in integration
- [#124](https://github.com/defrex/autobuild/pull/124) — Document dispatch dashboard pressure counters
- [#123](https://github.com/defrex/autobuild/pull/123) — Synchronize installed plugin resolution guidance
- [#122](https://github.com/defrex/autobuild/pull/122) — Restore the explicit runtime changelog entry
- [#110](https://github.com/defrex/autobuild/pull/110) — Require an explicit default agent runtime instead of silently defaulting to Claude
- [#121](https://github.com/defrex/autobuild/pull/121) — Allow per-ticket creation state overrides
- [#120](https://github.com/defrex/autobuild/pull/120) — Support aliased skill directories during vendoring
- [#119](https://github.com/defrex/autobuild/pull/119) — Limit setup retries and surface durable failures
- [#118](https://github.com/defrex/autobuild/pull/118) — Show actionable merge wait reasons
- [#117](https://github.com/defrex/autobuild/pull/117) — Allow safe local merges into dirty checkouts
- [#116](https://github.com/defrex/autobuild/pull/116) — Contain janitor failures per build
- [#115](https://github.com/defrex/autobuild/pull/115) — Make `ab init` agent-driven and stack-neutral
- [#114](https://github.com/defrex/autobuild/pull/114) — Remove managed dev-server support
- [#113](https://github.com/defrex/autobuild/pull/113) — Recover interrupted dispatches and expose queued builds
- [#112](https://github.com/defrex/autobuild/pull/112) — Add an offline local-git forge
- [#111](https://github.com/defrex/autobuild/pull/111) — Add a builtin Codex CLI agent runtime
- [#109](https://github.com/defrex/autobuild/pull/109) — Add build drill-down to the dispatch dashboard

## v0.2.0 — 2026-07-27

This release opens Autobuild up to third-party extension, adding a plugin adapter SDK with diagnostics and contract certification alongside plugin-registered forge, ticket source, workspace provider, and agent runtime adapters, backed by a reusable AgentRunner contract suite and documentation for the remote BuildStore protocol and plugin authoring. Getting started is considerably smoother: `ab init` now walks through a guided interactive survey with adapter onboarding and emits a lean, explicit configuration, while CLI help is layered by audience and command. Day-to-day operation gains a maintainer release command, version reporting with self-update during upgrades, and a dispatch dashboard that shows capacity and observation pressure with clearer key bindings and better spacing. Reliability work rounds things out, covering auto-merge failures and deferral duplicates, detached workspace recovery from published branch heads, and tighter quality gates via Biome and the Claude Code CLI.

- [#108](https://github.com/defrex/autobuild/pull/108) — Inset the dispatch dashboard from terminal edges
- [#107](https://github.com/defrex/autobuild/pull/107) — Generate lean explicit init configuration
- [#106](https://github.com/defrex/autobuild/pull/106) — Report versions and self-update Autobuild during upgrades
- [#105](https://github.com/defrex/autobuild/pull/105) — Add a maintainer release command
- [#104](https://github.com/defrex/autobuild/pull/104) — Give ab init a guided interactive survey
- [#103](https://github.com/defrex/autobuild/pull/103) — Label harvest proposals and reconcile Linear labels
- [#102](https://github.com/defrex/autobuild/pull/102) — Show dispatch capacity and observation pressure
- [#101](https://github.com/defrex/autobuild/pull/101) — Resolve package plugins from the consuming repository
- [#100](https://github.com/defrex/autobuild/pull/100) — Prevent duplicate auto-merge deferral observations
- [#99](https://github.com/defrex/autobuild/pull/99) — Reject duplicate plugin declarations with actionable diagnostics
- [#98](https://github.com/defrex/autobuild/pull/98) — Correct Pi authentication guidance
- [#97](https://github.com/defrex/autobuild/pull/97) — Handle unavailable auto-merge without stranding builds
- [#96](https://github.com/defrex/autobuild/pull/96) — Clarify dashboard key bindings
- [#95](https://github.com/defrex/autobuild/pull/95) — Adopt Biome quality gates
- [#94](https://github.com/defrex/autobuild/pull/94) — Run Claude sessions through the Claude Code CLI
- [#93](https://github.com/defrex/autobuild/pull/93) — Add interactive adapter onboarding to `ab init`
- [#92](https://github.com/defrex/autobuild/pull/92) — Layer CLI help by audience and command
- [#91](https://github.com/defrex/autobuild/pull/91) — Add a plugin authoring guide
- [#90](https://github.com/defrex/autobuild/pull/90) — Open role routing to plugin agent runtimes
- [#89](https://github.com/defrex/autobuild/pull/89) — Add workspace provider selection
- [#88](https://github.com/defrex/autobuild/pull/88) — Enable plugin ticket sources
- [#87](https://github.com/defrex/autobuild/pull/87) — Add plugin diagnostics and contract certification
- [#86](https://github.com/defrex/autobuild/pull/86) — Select plugin-registered forge adapters
- [#85](https://github.com/defrex/autobuild/pull/85) — Add reusable AgentRunner contract suite
- [#84](https://github.com/defrex/autobuild/pull/84) — Document the remote BuildStore protocol
- [#83](https://github.com/defrex/autobuild/pull/83) — Add third-party plugin adapter SDK
- [#82](https://github.com/defrex/autobuild/pull/82) — Focus implementation review ranges on target divergence
- [#81](https://github.com/defrex/autobuild/pull/81) — Recover detached workspaces from published branch heads
