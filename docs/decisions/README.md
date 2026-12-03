# Architectural Decision Records

Short records capturing *why* key architectural decisions were made (or outlining active `[OPEN]` trade-offs before implementation).

| ADR | Status | Summary |
|---|---|---|
| [`001-local-first.md`](001-local-first.md) | Decided | Local-first execution with Git worktrees; defer cloud-native agent runners |
| [`002-reactive-builds.md`](002-reactive-builds.md) | Decided | Reactive wake-on-event coordinators with self-scheduled timers |
| [`003-director-merge-authority.md`](003-director-merge-authority.md) | Decided | Director owns merge authority to prevent parallel merge thrash |
| [`004-implementation-stack.md`](004-implementation-stack.md) | Decided | Rust core (`ab` binary), language-independent extensions, CLI-first / MCP-ready |
| [`005-local-web-ui.md`](005-local-web-ui.md) | Decided | Local Vite Web UI served by `ab`, live file-backed turn streaming, message-first control |
