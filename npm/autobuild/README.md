# `@defrex/autobuild`

Prebuilt native `ab` CLI for **Autobuild 2.0** — agent-led software development over a durable local message board.

Each platform package ships four binaries: `ab` and its companion adapters `ab-tickets-github`, the GitHub Issues ticket adapter that `ab` runs when `[tickets].source = "github"`, `ab-tickets-linear`, the Linear ticket adapter that `ab` runs when `[tickets].source = "linear"`, and `ab-forge-github`, the GitHub forge (pull request) adapter. All three companions are found next to `ab` automatically.

Binaries are distributed via platform-specific `optionalDependencies` with **zero `postinstall` scripts**, so installs work cleanly under `bun`, `npm`, `pnpm`, and `--ignore-scripts`.

## Install

During the 2.0 beta cycle, install from the `beta` dist-tag:

```bash
# Bun
bun add -D @defrex/autobuild@beta

# npm
npm i -D @defrex/autobuild@beta

# pnpm
pnpm add -D @defrex/autobuild@beta
```

### Pinning an exact version

Because all platform packages under `optionalDependencies` are pinned to the exact same version as `@defrex/autobuild`, pinning one exact version in `package.json` updates the native `ab` binary atomically across every developer machine:

```json
{
  "devDependencies": {
    "@defrex/autobuild": "2.0.0-alpha.1"
  }
}
```

## Repo setup and skill upgrades

Initialize Autobuild in your repository:

```bash
ab init
```

When upgrading `@defrex/autobuild` to a newer version that updates bundled role skills, refresh your vendored skills with:

```bash
ab init --overwrite-skills
```

## Supported platforms

| Platform | Architecture | Package |
| --- | --- | --- |
| macOS (`darwin`) | Apple Silicon (`arm64`) | `@defrex/autobuild-darwin-arm64` |
| macOS (`darwin`) | Intel (`x64`) | `@defrex/autobuild-darwin-x64` |
| Linux (`linux`, static musl) | x86_64 (`x64`) | `@defrex/autobuild-linux-x64` |
| Linux (`linux`, static musl) | ARM64 (`arm64`) | `@defrex/autobuild-linux-arm64` |

Make sure optional dependencies are enabled when installing (do not pass `--no-optional` or `--omit=optional`). Standalone release tarballs and checksums are also published on [GitHub Releases](https://github.com/defrex/autobuild/releases).

## Dist-tags (`beta`, `next`, `latest`)

- Beta pre-releases (`-beta` / `-beta.*`, such as `2.0.0-beta.1`) are published under the **`beta`** dist-tag so 1.x users on `latest` are unaffected.
- Other pre-release versions containing a `-` suffix (such as `2.0.0-alpha.1` or `2.0.0-rc.1`) are published under the **`next`** dist-tag.
- Stable `2.x.y` releases are published under the **`latest`** dist-tag.
