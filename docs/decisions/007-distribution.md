# ADR 007: Distribution & Release Packaging (GitHub Releases + npm Binary Packages)

- **Status:** Decided
- **Date:** 2026-12-04

## Context

Autobuild 1.x was written in TypeScript/Bun and distributed on npm as `@defrex/autobuild`. Autobuild 2.0 is a native Rust CLI (`ab`) that bundles SQLite (`rusqlite` with `bundled`) into a single self-contained binary (the Terminal UI is native; there is no embedded Web UI in 2.0, see ADR 006's T-68 amendment).

Consuming repositories fall into two groups:
1. **JavaScript / TypeScript projects (including existing 1.x users)** that want to pin `@defrex/autobuild` in `package.json`, install with `bun`/`npm`/`pnpm`, and bump the version cleanly across every developer machine via lockfile updates.
2. **Non-JS / standalone users** who want a zero-toolchain native install (`curl | sh`, Homebrew, or `cargo binstall`).

Meanwhile, npm `postinstall` scripts that download binaries at install time are increasingly blocked by default in `bun`, `pnpm`, and `--ignore-scripts` environments.

## Decision

### 1. GitHub Releases as the Canonical Artifact Source
Every tagged release (`v<semver>`, e.g. `v2.0.0-alpha.1` or `v2.0.0`) is built by GitHub Actions and publishes versioned tarballs plus `SHA256SUMS.txt` to GitHub Releases.

**Launch target matrix:**
- `aarch64-apple-darwin` (macOS Apple Silicon)
- `x86_64-apple-darwin` (macOS Intel)
- `x86_64-unknown-linux-musl` (Linux x64 static — avoids glibc version mismatches across distros)
- `aarch64-unknown-linux-musl` (Linux arm64 static)

Release builds compile the Rust binary directly (no frontend build step) and use `[profile.release]` (`lto = "thin"`, `strip = true`, `codegen-units = 1`) for compact binaries.

### 2. Primary JS/TS Channel: `@defrex/autobuild` on npm via `optionalDependencies`
We keep the existing `@defrex/autobuild` package name and `ab` bin entry, shipping prebuilt binaries via platform-specific `optionalDependencies` (the `esbuild`/`biome`/`oxc`/`turbo` pattern) with **zero `postinstall` scripts**:

- **Wrapper package:** `@defrex/autobuild`
  - Contains `bin/ab.js` (a small Node/Bun-compatible launcher that resolves the installed platform package binary via `require.resolve` and forwards stdio, signals, and exit code; prints a clear diagnostic if no matching platform binary is installed).
  - Lists all platform packages under `optionalDependencies` pinned to the **exact** release version.
- **Platform binary packages:**
  - `@defrex/autobuild-darwin-arm64` (`"os": ["darwin"]`, `"cpu": ["arm64"]`)
  - `@defrex/autobuild-darwin-x64` (`"os": ["darwin"]`, `"cpu": ["x64"]`)
  - `@defrex/autobuild-linux-x64` (`"os": ["linux"]`, `"cpu": ["x64"]`)
  - `@defrex/autobuild-linux-arm64` (`"os": ["linux"]`, `"cpu": ["arm64"]`)

**npm dist-tags & consuming-repo pin updates:**

Stable (`latest`) releases also advance `beta` on all five npm packages when the tag is absent or strictly older by SemVer. Equal versions are retry no-ops; newer versions (including newer prereleases) are preserved based on each registry read. Within one workflow run, each platform package finishes publishing (or skipping an existing version) and beta promotion before the wrapper is processed. Cross-release registry read/write races are outside this ordering guarantee. Prerelease publishing is unchanged.
- Alpha pre-release tags (`-alpha` / `-alpha.*`, e.g. `2.0.0-alpha.3`) publish under dist-tag **`alpha`**; beta pre-release tags (`-beta` / `-beta.*`, e.g. `2.0.0-beta.1`) publish under dist-tag **`beta`**; other pre-release tags containing `-` (e.g. `2.0.0-rc.1`) publish under dist-tag **`next`**, so 1.x users on `latest` are unaffected.
- Stable `2.x.y` tags publish under **`latest`**.
- Consuming JS projects pin `@defrex/autobuild` directly in `package.json` (`devDependencies`) and update their pin via normal package-manager commands (e.g. `bun add -D @defrex/autobuild@beta` or pinning an exact version `"2.0.0-beta.1"`). Because `optionalDependencies` are exact-pinned, updating the single `@defrex/autobuild` entry atomically updates the `ab` binary across all developer machines on install.
- When a release also updates default role skills, consuming repos merge them into their vendored (possibly customized) skills with `ab skills upgrade` ([ADR 017](017-skill-upgrades.md)), or reset to the defaults with `ab init --overwrite-skills`.

### 3. Single Version Source of Truth & Release Cut Flow
- `Cargo.toml` (`[package].version`) is the single source of truth for the release version.
- A lightweight release helper script (`scripts/release.sh` or `scripts/release.mjs`) bumps `Cargo.toml`, updates `Cargo.lock` and `npm/` manifests (or CI stamps `npm/` manifests from the tag), verifies the tag matches `Cargo.toml`, and tags `v<version>`.
- GitHub Actions builds all targets, creates the GitHub Release, publishes the platform npm packages first, and publishes `@defrex/autobuild` last (so the wrapper never references unpublished platform versions).
- Align `Cargo.toml` license metadata with 1.x (`Apache-2.0`) before publishing 2.0 packages.

### 4. Standalone & Rust Ecosystem Channels (Layered on the Same Releases)
- **`cargo binstall`:** Add `[package.metadata.binstall]` to `Cargo.toml` pointing at the GitHub Release tarball naming convention (zero extra CI cost).
- **Standalone shell installer (`install.sh`) & Homebrew tap (`defrex/homebrew-tap`):** Pull the exact same GitHub Release tarballs and checksums; wired as a follow-up once the core GitHub Release + npm pipeline is verified.

### 5. Companion Adapter Binaries
- Companion binaries are built from the same workspace (`default-members`) and ship **inside the same artifacts** as `ab`, never as separate packages: every release tarball contains `ab`, `ab-tickets-github` (GitHub Issues ticket adapter), `ab-tickets-linear` (Linear ticket adapter) and `ab-forge-github` (GitHub forge / pull request adapter), all `0755`, and every `@defrex/autobuild-<platform>` npm package contains `bin/ab`, `bin/ab-tickets-github`, `bin/ab-tickets-linear` and `bin/ab-forge-github`. `ab` resolves companions as siblings of its own executable, so both layouts work with no configuration.
- `release.yml` verifies (`test -x`, `lipo` / static-musl `readelf`, `--version`), packages and extracts `ab` and every companion; `scripts/stage-npm-packages.mjs` stages each sibling companion next to each `ab` and fails strict mode naming every missing (companion, target) pair. Future companions follow the same pattern.
- **Known gap:** `cargo install --git` and `cargo binstall` install only the `ab` binary of the root `autobuild` package, so they do not deliver `ab-tickets-github`, `ab-tickets-linear` or `ab-forge-github`. Tarball and npm bundling remain mandatory; users of those channels who need `[tickets].source = "github"`, `[tickets].source = "linear"` or the GitHub forge adapter must install the companions separately (e.g. from the release tarball) or point `[tickets].command` at `ab-tickets-github` / `ab-tickets-linear`.

## Consequences

- **Zero runtime friction in JS repos:** `bun`, `npm`, `pnpm`, `npx`/`bunx`, lockfile pinning, and `--ignore-scripts` all work out of the box with no `postinstall` network fetches.
- **Clean 1.x → 2.x migration path:** Existing `@defrex/autobuild` consumers can test 2.0 via `@defrex/autobuild@next` and promote to `latest` when ready.
- **No duplicate builds across channels:** Every channel (npm, standalone installer, Homebrew, `cargo binstall`) redistributes the exact same signed/checksummed GitHub Release binaries.

## Deferred (`[OPEN]`)

- **Windows support:** `x86_64-pc-windows-msvc` / `@defrex/autobuild-win32-x64` deferred until Windows worktree/runner support is prioritized.
- **Homebrew tap & `install.sh` automation:** Follow-up ticket once npm + GitHub Releases are live.
- **`crates.io` & AUR (`autobuild-bin`):** Deferred until post-alpha stabilization.
- **Skill version drift warning:** Detecting when a consuming repo's vendored `.agents/skills/ab-*` lag behind the installed `ab` binary version and prompting `ab init --overwrite-skills`.
- **Companion binaries via `cargo install` / `cargo binstall`:** Follow-up ticket to deliver `ab-tickets-github`, `ab-tickets-linear` and `ab-forge-github` through the Rust channels (e.g. binstall `bin-dir` multi-binary metadata or a dedicated installable package).
- **npm trusted publishing (OIDC):** Initial alpha publishing uses a granular `NPM_TOKEN` (max 90-day expiry) because npm trusted publishers can only be configured after the 5 package names exist; switch to OIDC trusted publishing once the first release establishes the packages.
