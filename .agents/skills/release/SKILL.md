---
name: release
description: Cut, verify, and troubleshoot Autobuild 2.0 releases on GitHub Releases and npm (@defrex/autobuild and its platform binary packages). Use when preparing a new v2.x release, rotating npm publishing credentials, or debugging .github/workflows/release.yml.
---

# Releasing Autobuild 2.0

This repository ships Autobuild 2.0 as a single self-contained Rust binary (`ab`, with bundled SQLite) via **GitHub Releases** and **`@defrex/autobuild` on npm** (using exact-pinned platform `optionalDependencies` with zero `postinstall` scripts). See [`docs/decisions/007-distribution.md`](../../../docs/decisions/007-distribution.md) for the full architectural rationale.

---

## 1. How the Release Pipeline Works

Stable (`latest`) releases also advance `beta` on all five npm packages when the tag is absent or strictly older by SemVer. Equal versions are retry no-ops; newer versions (including newer prereleases) are preserved based on each registry read. Within one workflow run, each platform package finishes publishing (or skipping an existing version) and beta promotion before the wrapper is processed. Cross-release registry read/write races are outside this ordering guarantee. Prerelease publishing is unchanged.

Promotion runs in CI using `secrets.NPM_TOKEN`. Registry lookup, JSON validation, and SemVer errors stop the job. Each beta mutation retries up to five times with two seconds between failures; exhaustion stops subsequent packages.

### Key Files
- `Cargo.toml` — Single version source of truth (`[package].version`), `[profile.release]` (`lto = "thin"`, `strip = true`, `codegen-units = 1`), and `[package.metadata.binstall]` metadata.
- `npm/autobuild/` — Wrapper package template (`@defrex/autobuild`) containing `bin/ab.js` (Node/Bun launcher resolving the matching platform binary via `require.resolve`), `package.json`, and `README.md`.
- `scripts/release.mjs` — Cuts a release locally: validates SemVer and clean branch (`main` by default), updates `Cargo.toml` + `Cargo.lock` + `npm/autobuild/package.json`, commits `release: v<version>` (skipped if manifests already match), creates annotated tag `v<version>` (storing curated release notes from `--notes-file`), and optionally runs `git push --atomic origin <branch> v<version>`. Also provides `--next-alpha-version [--check-npm]`, `--stamp-version <version>`, `--previous-tag <ver|tag>`, and `--render-notes <tag>` for CI release notes rendering.
- `scripts/stage-npm-packages.mjs` — Stages publish-ready directories for the 4 platform packages + `@defrex/autobuild` wrapper with exact pinned versions and `0755` binary permissions.
- `.github/workflows/release.yml` — Triggered on tag pushes matching `v2.*` (plus dry-run checks on `main` pushes/PRs touching release files and `workflow_dispatch`).
- `.github/workflows/alpha-release.yml` — Automated `alpha` channel releases from `main` on product/packaging changes with a 5-minute trailing-edge debounce, single-flight concurrency coalescing, ephemeral version stamping (no bot commits to `main`), GitHub Release pruning (keeps latest 5 alpha releases while preserving git tags and immutable npm packages), and manual `workflow_dispatch`.

### Build & Publish Flow in CI
1. **`prepare`**: Verifies tag `v<version>` matches `Cargo.toml` and `npm/autobuild/package.json` via `node scripts/release.mjs --verify-tag`. Determines dist-tag:
   - Alpha pre-releases (`-alpha` / `-alpha.*`, e.g. `2.0.0-alpha.3`) → GitHub **prerelease**, npm dist-tag **`alpha`**.
   - Beta pre-releases (`-beta` / `-beta.*`, e.g. `2.0.0-beta.1`) → GitHub **prerelease**, npm dist-tag **`beta`**.
   - Other versions containing `-` (e.g. `2.0.0-rc.1`) → GitHub **prerelease**, npm dist-tag **`next`**.
   - Stable versions (e.g. `2.0.0`, `2.1.0`) → GitHub release, npm dist-tag **`latest`**.
2. **`build-binary`** (4-target matrix):
   - `aarch64-apple-darwin` on `macos-15` → `@defrex/autobuild-darwin-arm64`
   - `x86_64-apple-darwin` on `macos-15` (cross-compiled) → `@defrex/autobuild-darwin-x64`
   - `x86_64-unknown-linux-musl` on `ubuntu-24.04` (static musl) → `@defrex/autobuild-linux-x64`
   - `aarch64-unknown-linux-musl` on `ubuntu-24.04-arm` (static musl) → `@defrex/autobuild-linux-arm64`
3. **`create-release`**: Packages `autobuild-v<version>-<target>.tar.gz` + `SHA256SUMS.txt`, renders human-readable release notes via `node scripts/release.mjs --render-notes <tag>` (preferring curated notes stored in the annotated git tag, with a concise fallback if omitted), and publishes the GitHub Release.
4. **`publish-npm`**: Extracts binaries, runs `scripts/stage-npm-packages.mjs`, verifies `npm pack --dry-run` and runs a real `node bin/ab.js --version` smoke test, then publishes all 4 platform packages **first** and `@defrex/autobuild` **last** with `--access public --tag <next|latest> --provenance`. Each publish uses `publish_if_missing`, so retries after a partial publish are idempotent.

### Automated Alpha Channel (`.github/workflows/alpha-release.yml`)
Every push to `main` touching releasable paths (`src/**`, `crates/**`, `skills/**`, `npm/**`, `Cargo.toml`, `Cargo.lock`, `LICENSE`, `scripts/release.mjs`, `scripts/stage-npm-packages.mjs`, `.github/workflows/alpha-release.yml`) automatically publishes a prerelease on the **`alpha`** channel:
- **Debounce & coalescing:** Runs under `concurrency: { group: alpha-release, cancel-in-progress: false }` with a 5-minute trailing-edge debounce in `prepare`. If another push queues a newer run during the wait, the older run yields cleanly without building; publishes are never cancelled mid-flight.
- **No commits back to `main`:** CI computes the next sequential `<base>-alpha.<N>` (`2.0.0-alpha.N` while `Cargo.toml` is `2.0.0-*`, or `<major>.<minor>.<patch+1>-alpha.N` once `Cargo.toml` is stable) via `node scripts/release.mjs --next-alpha-version --check-npm`, stamps `Cargo.toml` + `Cargo.lock` + `npm/autobuild/package.json` ephemerally in each build runner (`--stamp-version`), creates tag `v<version>` directly on the `main` commit via `gh release create --target <sha>`, and publishes to `@defrex/autobuild@alpha`.
- **No double-release on beta/stable cuts:** Skips `push` runs when the only changes since the previous `v*-alpha.*` tag are `release: ` version-bump commits.
- **GitHub Release pruning:** Keeps the latest **5** alpha GitHub Releases (deleting older alpha Release entries while preserving git tags and immutable npm packages) so alpha churn never crowds the Releases page or the update checker.
- **Manual trigger / dry-run:**
  ```bash
  gh workflow run alpha-release.yml --repo defrex/autobuild --ref main -f skip_debounce=true -f dry_run=false
  gh workflow run alpha-release.yml --repo defrex/autobuild --ref main -f skip_debounce=true -f dry_run=true
  ```

---

## 2. GitHub ↔ npm Auth & Credentials

### Current Setup (`NPM_TOKEN`)
- **GitHub Actions secret:** `NPM_TOKEN` on `defrex/autobuild` (check with `gh secret list --repo defrex/autobuild`).
- **npm token:** Granular Access Token named `autobuild-github-actions` on `npmjs.com` (`defrex` account):
  - Scoped to `@defrex` (covers all 5 `@defrex/autobuild*` packages, no org access).
  - Permission: **Read and write (publish and stage)** with **Bypass 2FA** enabled.
  - Expiration: 90-day max (initial token expires **March 4, 2027**).
- **To rotate `NPM_TOKEN`:** Generate a new Granular Access Token on `https://www.npmjs.com/settings/defrex/tokens/new` with the settings above and run:
  ```bash
  gh secret set NPM_TOKEN --repo defrex/autobuild
  ```

### Planned Migration: npm OIDC Trusted Publishing
npm restricts bypass-2FA publishing tokens starting **January 2027**. Now that `v2.0.0-alpha.1` has established all 5 package names on npm, migrate off `NPM_TOKEN` by:
1. Configuring GitHub Actions Trusted Publishing (`defrex/autobuild`, workflows `release.yml` and `alpha-release.yml`) on each of the 5 packages on `npmjs.com`:
   - `@defrex/autobuild`
   - `@defrex/autobuild-darwin-arm64`
   - `@defrex/autobuild-darwin-x64`
   - `@defrex/autobuild-linux-x64`
   - `@defrex/autobuild-linux-arm64`
2. Updating `.github/workflows/release.yml` to remove the `NPM_TOKEN` guard and rely on `id-token: write` OIDC auth (ensure npm CLI >= 11.5.1 on the runner).
3. Deleting `NPM_TOKEN` from GitHub secrets and revoking `autobuild-github-actions` on `npmjs.com`.

---

## 3. Step-by-Step Release Checklist

### 1. Pre-flight checks
- Confirm you are on `main` with a clean working tree and no active builds about to merge onto `main`:
  ```bash
  git status -s
  cargo run --quiet -- status
  ```
- Check current version and latest tags:
  ```bash
  node scripts/release.mjs --print-version
  git tag -l 'v2.*' --sort=-v:refname | head -n 5
  ```
- Run full verification if recent commits haven't just been verified:
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
  ```

### 2. Write human-usable release notes
GitHub Release notes are rendered **directly inside Mission Control's `Autobuild Update` modal** right above the `[Upgrade]` button (as well as on GitHub Releases). Write them for someone deciding whether to click Upgrade, not as a commit dump.

Find the previous release on the same track and review what changed since then:
```bash
PREV_TAG="$(node scripts/release.mjs --previous-tag <version>)"
git log --first-parent --no-merges "${PREV_TAG}..HEAD" --oneline
```
Read the relevant PR descriptions, commit bodies, or updated docs when commit titles aren't enough to explain the user-facing impact, then draft a short Markdown file (e.g. `/tmp/release-notes-v<version>.md`) following these rules:

- **Focus on user experience:** Highlight what changes how someone uses Autobuild — Mission Control UI, CLI commands, agent/runner behavior, skill updates, config defaults, or migration steps. Skip internal refactors, `Repo:`-only config tweaks, test-only changes, and version bumps.
- **High-level prose, not a long bulleted changelog:** Prefer 1–3 concise, scannable paragraphs grouped by theme. Avoid long commit-by-commit or PR-by-PR bullet lists.
- **No install instructions or redundant version header:** Do not include `bun add`, `npm i`, `cargo binstall`, or `sha256sum` commands, and do not start with `## Autobuild v<version>` — the modal title and `[Upgrade]` button already handle both.
- **Link to the full diff:** End with `[Full changelog](https://github.com/defrex/autobuild/compare/<prev-tag>...v<version>)` (or omit it and `release.yml`'s `--render-notes` step will append it automatically).

Example tone and length:
```markdown
Mission Control now streams live `@agent` activity as it happens, including summarized tool calls for Claude runs so you can follow specialist progress without opening raw logs.

Repository setup and workspace hygiene got a major cleanup: `ab init` is lighter and agent-driven, `ab doctor` replaces `ab init --validate` for diagnosing setup issues, and build worktrees now live outside your checkout under the XDG state directory.

You can also move tickets across repositories with `ab ticket export` / `ab ticket import`, plug in custom agent runners via the new runner adapter contract, and rely on the simplified `"autobuild"` default GitHub label (with a warning if your repo still uses `autobuild:doing`).

[Full changelog](https://github.com/defrex/autobuild/compare/v2.0.0-beta.4...v2.0.0-beta.5)
```

**Website screenshots:** If the log shows Mission Control UI changes (how it looks or navigates), refresh the autobuild.run TUI captures before cutting: run `packages/website/scripts/tui-screens.sh` and retake `packages/website/src/og.png` (see `packages/website/README.md`). Update the `scenes/*.json` key sequences and channel names if navigation changed, and keep the marketing fixture story from `scripts/website-fixture.patch` intact. If you can't do it now, file a `Repo:` ticket for it rather than letting the captures go stale.

### 3. Dry-run the version bump & tag
Pick the next SemVer version (e.g. `2.0.0-beta.6` for `beta`, `2.0.0-rc.1` for `next`, or `2.0.0` for `latest`; `alpha` releases are normally cut automatically by `alpha-release.yml`) and preview:
```bash
node scripts/release.mjs <version> --notes-file /tmp/release-notes-v<version>.md --dry-run
```

### 4. Cut, tag, and push atomically
```bash
node scripts/release.mjs <version> --notes-file /tmp/release-notes-v<version>.md --push
```
This updates `Cargo.toml`, `Cargo.lock`, and `npm/autobuild/package.json` (if changed), commits `release: v<version>`, creates an annotated tag `v<version>` carrying the release notes (no extra changelog file committed to `main`), and pushes `main` + `v<version>` atomically to `origin`.

### 5. Watch the GitHub Actions Release workflow
```bash
gh run list --repo defrex/autobuild --limit 3
gh run watch <run-id> --repo defrex/autobuild --exit-status
```
Wait until all jobs succeed (`Prepare release metadata`, all 4 `Build binary` jobs, `Create GitHub Release`, and `Stage and publish npm packages`).

### 6. Verify published artifacts
```bash
gh release view v<version> --repo defrex/autobuild
npm dist-tag ls @defrex/autobuild
npm view @defrex/autobuild@<version> version optionalDependencies
```
Confirm the GitHub Release body reads cleanly for the Mission Control Update modal (and if needed, tweak it directly via `gh release edit v<version> --notes-file ...`). *(Note: npm's CDN can take 1–2 minutes after `npm publish` returns before `npm dist-tag ls` reflects the new version.)*

### 7. Updating consuming JavaScript projects
In any consuming JS/TS repo:
```bash
bun add -D @defrex/autobuild@<version>   # or @defrex/autobuild@next
./node_modules/.bin/ab --version
```
If default role skills changed in the release, optionally refresh vendored skills:
```bash
./node_modules/.bin/ab init --overwrite-skills
```
*(Check `git diff .agents/skills/` afterward if the consuming repo has local customizations in vendored skills.)*

---

## 4. Local Staging Dry-Run (Testing Packaging Without Publishing)

To test `stage-npm-packages.mjs` and `npm/autobuild/bin/ab.js` locally against a compiled host binary:
```bash
cargo build --release
node scripts/stage-npm-packages.mjs \
  --version "$(node scripts/release.mjs --print-version)" \
  --host-binary target/release/ab \
  --out-dir /tmp/ab-stage-test \
  --dry-run
node /tmp/ab-stage-test/autobuild/bin/ab.js --version
```
You can also trigger a full CI dry-run (all 4 targets, no publishing) without tagging via:
```bash
gh workflow run release.yml --repo defrex/autobuild --ref main -f dry_run=true
```

---

## 5. Troubleshooting & Gotchas

For stable releases, check all five beta tags after CI completes. If promotion fails, inspect registry/authentication errors or invalid tag data and rerun the workflow after correcting the cause; already-published packages still receive the beta check. No local NPM_TOKEN is needed.

The read-only helper `node scripts/release.mjs --should-advance-tag <candidate> [current]` prints exactly `true` or `false` with exit 0; missing/empty current advances. Invalid SemVer or arguments exit 1. It needs no repository manifests, Git, or npm.

- **Failed CI run before anything published:** If a build job fails before `Create GitHub Release` or `Publish npm packages` runs (confirm via `gh release view` and `npm view`), fix the issue on `main`, delete the unpublished tag locally and remotely (`git tag -d v<ver> && git push origin :refs/tags/v<ver>`), and re-run `node scripts/release.mjs <ver> --push`.
- **Never re-tag a version already published to npm:** npm versions are immutable. If a release fails partway through npm publish, re-running the failed workflow job is safe (`publish_if_missing` skips already-published packages); if code needs a fix after publishing, bump to the next version (e.g. `alpha.2`).
- **Retired GitHub Actions runner labels:** macOS runner images retire periodically (e.g. `macos-14` retired in favor of `macos-15`). If macOS jobs fail immediately with `The configuration '...' is not supported`, update the `os:` field for `darwin-*` in `.github/workflows/release.yml`.
- **Transient GitHub API 502s in `gh run watch`:** `gh run watch` occasionally exits non-zero on a transient 502 while the workflow is still healthy — check `gh run view <run-id> --repo defrex/autobuild` before assuming failure.
