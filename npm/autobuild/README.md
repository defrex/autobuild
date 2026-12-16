# `@defrex/autobuild`

Prebuilt native `ab` CLI for **Autobuild 2.0** — agent-led software development over a durable local message board.

Each platform package ships four binaries: `ab` and its companion adapters `ab-tickets-github`, the GitHub Issues ticket adapter that `ab` runs when `[tickets].source = "github"`, `ab-tickets-linear`, the Linear ticket adapter that `ab` runs when `[tickets].source = "linear"`, and `ab-forge-github`, the GitHub forge (pull request) adapter. All three companions are found next to `ab` automatically.

Binaries are distributed via platform-specific `optionalDependencies` with **zero `postinstall` scripts**, so installs work cleanly under `bun`, `npm`, `pnpm`, and `--ignore-scripts`.

## Install

**Upgrading from 1.x?** Finish active builds and export your tickets with the old CLI before upgrading. Follow the [migration checklist](https://github.com/defrex/autobuild/blob/main/skills/guide/references/migrate-1x.md).

For a new project, choose your package manager.

```bash
# Bun
bun add -D @defrex/autobuild

# npm
npm i -D @defrex/autobuild

# pnpm
pnpm add -D @defrex/autobuild
```

### Pinning an exact version

Because all platform packages under `optionalDependencies` are pinned to the exact same version as `@defrex/autobuild`, pinning one exact version in `package.json` updates the native `ab` binary atomically across every developer machine:

```json
{
  "devDependencies": {
    "@defrex/autobuild": "2.0.0"
  }
}
```

## Repo setup and skill upgrades

Run this from your repository root in your terminal. On a fresh checkout, the first `ab up` prepares a personal, Git-ignored setup and launches a setup agent to finish configuration with you, then starts the dashboard.

```bash
npx ab up
```

Use `npx ab init` to set up (or repair) explicitly, or `npx ab init --shared` for a committed, team-shared setup.

See [Getting started](https://www.autobuild.run/docs/getting-started/) for the walkthrough. After upgrading within 2.x, use `npx ab skills upgrade` to merge new defaults into your installed skills. Review the changes before committing.

## Supported platforms

| Platform | Architecture | Package |
| --- | --- | --- |
| macOS (`darwin`) | Apple Silicon (`arm64`) | `@defrex/autobuild-darwin-arm64` |
| macOS (`darwin`) | Intel (`x64`) | `@defrex/autobuild-darwin-x64` |
| Linux (`linux`, static musl) | x86_64 (`x64`) | `@defrex/autobuild-linux-x64` |
| Linux (`linux`, static musl) | ARM64 (`arm64`) | `@defrex/autobuild-linux-arm64` |

Make sure optional dependencies are enabled when installing (do not pass `--no-optional` or `--omit=optional`). Standalone release tarballs and checksums are also published on [GitHub Releases](https://github.com/defrex/autobuild/releases).

## Dist-tags

Stable releases use `latest`. Alpha and beta releases use `alpha` and `beta` respectively. Other prereleases use `next`.

Stable (`latest`) releases also advance `beta` on all five npm packages when the tag is absent or strictly older by SemVer. Equal versions are retry no-ops; newer versions (including newer prereleases) are preserved based on each registry read. Within one workflow run, each platform package finishes publishing (or skipping an existing version) and beta promotion before the wrapper is processed. Cross-release registry read/write races are outside this ordering guarantee. Prerelease publishing is unchanged.
