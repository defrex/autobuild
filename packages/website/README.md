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

## Frozen 1.x content

The site was ported unchanged from the 1.x `main` branch at
`b01de2c27e17236a578961befc4be0c35c19c441`. Until the 2.0 content refresh:

- `src/hero-frame.txt`, the hero dashboard, is a frozen capture of a 1.x
  `ab dispatch` frame. The frame parser it renders through is vendored in
  `src/frame-parse.ts`. The 1.x capture and drift-check tooling was not ported.
- `src/og.png`, the link-preview card, is a frozen 1.x screenshot of the card
  page in `src/og.ts`. The screenshot tooling was not ported either, so the card
  will not follow changes to the headline, frame or styles.
- The landing copy in `src/constants.ts` and `src/page.ts`, and the docs in
  `content/docs/`, are the 1.x text.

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
`packages/website/content/` on `main`. Until `main-v2` becomes `main`, those
links 404, because `main` is still the 1.x tree.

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
