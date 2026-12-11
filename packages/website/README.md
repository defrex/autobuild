# Autobuild website

The static marketing site and public documentation for
[autobuild.run](https://www.autobuild.run). It belongs to this repository's
configuration, not the product: it is never shipped to Autobuild users or
published to npm.

This is a standalone Bun package. There is no JS workspace at the repository
root, and nothing outside `packages/website/` is read at build or test time.
Run every command from this directory:

```sh
bun install          # dev types only; the site has no runtime dependencies
bun run dev          # serve locally on port 3300 (PORT overrides)
bun run build        # write static files into dist/
bun test             # the package's unit and integration tests
bun run docs:baseline  # refresh src/docs-baseline/ (see below)
```

`dist/` needs no runtime or environment variables; any static host that serves
directory index files can serve it. The dev server redirects slashless docs URLs
to canonical trailing-slash paths.

## Deploy

The Vercel project `autobuild-website` builds every PR and deploys `main`, with
Root Directory `packages/website`, Build Command `bun run build` and Output
Directory `dist`. This repository's `ab verify` also runs the tests and a build
from inside the package.

## Landing page

The landing page (`src/page.ts`, styled by `src/home.css`) implements the 2.0
website design. Its copy lives in `src/page.ts` and `src/constants.ts`. Docs
pages keep their own stylesheet, `src/styles.css`, served as `site.css`.

`src/assets/` holds the images the page serves under `/assets/`:

- `<scene>-<size>.mp4` and `.png` are real recordings of `ab ui --fixture`,
  with the poster frame as the still. There are two scenes, `dashboard` and
  `channels`, each recorded at three terminal sizes: `desktop` (141x38),
  `tablet` (96x44) and `phone` (44x44). Phones and tablets therefore get a
  layout the TUI itself drew for their shape. The page serves the stills in a
  responsive `<picture>`. `bindTuiVideos` (in `src/home-client.ts`) swaps in
  the video for the current breakpoint, re-picks it when the breakpoint
  changes, plays it only while it is on screen, and leaves the stills in place
  for visitors who prefer reduced motion. `src/screens.ts` holds the sizes and
  breakpoints.
- `grain.png` is the tiled background grain, and `halo-*.png` are the
  amber halftone washes behind the hero, the body sections and the closing
  call to action.

To regenerate the recordings after the TUI or a scene changes, build `ab` and
run `scripts/tui-videos.sh path/to/ab`. Each `scenes/<scene>-<size>.json` is a
recording script for `ab ui --fixture --record` (see the "Headless recording"
section of `docs/design/interface.md`). `scripts/tui_video.py` then
rasterizes each asciicast with Pillow into an H.264 MP4 and a poster, using
JetBrains Mono, the screenshot palette and 8x16 CSS px cells at 2x. It needs
`ffmpeg` and JetBrains Mono; set `JETBRAINS_MONO_DIR` if the font is not
installed system-wide. To add a size, add a `SCREEN_VARIANTS` entry and its
scene scripts. Its pixel size is `((cols*8+40)*2) x ((rows*16+40)*2)`.

`src/og.png`, the link-preview card, is a 1200x630 screenshot of the card page
`renderOgCard` in `src/og.ts` renders. To retake it after changing the
headline, styles or `dashboard-desktop.png`, run `bun run build`, write
`renderOgCard()` to `dist/og-card.html`, serve `dist/` and screenshot that page
at 1200x630 with a headless browser once the webfont has loaded.

## Frozen 1.x docs

The docs in `content/docs/` are still the 1.x text, ported unchanged from the
1.x `main` branch at `b01de2c27e17236a578961befc4be0c35c19c441`.

## Docs content

`content/` mirrors the 1.x repository layout, so link resolution and repo paths
behave as they did there. Published pages are `content/docs/*.md` files with
opt-in YAML frontmatter:

```yaml
---
title: Example page
group: guides
order: 10
description: What you will learn.
# Optional short nav label and route override:
label: Example
slug: example
---

# Example page
```

The opening h1 must match `title` and is consumed into the existing page layout.
Groups sort as `start`, `concepts`, `guides`, `reference`, then by numeric `order`
and filename. The filename stem is the default slug; `slug: ""` selects `/docs/`.
Routes use `/docs/<slug>/` and emit directory indexes. Slugs contain lowercase
letters, digits and single hyphens. Metadata and route collisions fail the build.

Files without frontmatter are reference-only and never published. The ones in
`content/docs/`, and `content/packages/hosted-dispatcher/README.md`, are kept
only because published pages link to them and link checking needs the targets
to exist.

Use relative Markdown links such as `[Builds](builds.md#one-build)` so GitHub
resolves them. The generator maps links to published files to their site routes,
preserving queries and fragments. Reference-only Markdown targets, and the
`repo/` links in the docs navigation, point at the frozen 1.x snapshot on GitHub,
since those paths do not exist on 2.0. Missing Markdown targets fail the build.
External links and same-page anchors stay as written. Keep article text in
Markdown, not in website TypeScript.

Each page's "Edit this page" link points at its source under
`packages/website/content/` on `main`.

Build and dev requests discover pages afresh; adding a file requires no website
registry edit.

## Docs baselines

Each published page has a snapshot of its text hash, headings, code and
metadata in `src/docs-baseline/<source stem>.json`, and the docs integration
test fails when one is stale. After changing, adding or removing a published
page, or when a reconcile meets a conflict in that directory, run
`bun run docs:baseline` and commit its output instead of hand-editing or
hand-merging it. The command is idempotent and removes files for pages that are
no longer published.
