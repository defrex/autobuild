---
name: verify-ui-website
description: Agent-verify step - inspect the marketing site's rendered frames against the approved reference screenshots. Invoked by the build-runner for verify:ui-website; takes only the build slug. Repository-local, not a shipped ab-* skill.
disable-model-invocation: true
---

# /verify-ui-website <build>

Large scratch belongs under the session's `.ab/` directory (prefer `$AB_CONTEXT_DIR`),
not `/tmp`: this includes ad-hoc PostgreSQL data/cluster directories, Cargo target
directories, browser profiles, and database copies. Configure `PGDATA`,
`CARGO_TARGET_DIR`, and explicit browser profile paths for those resources.
Keep `TMPDIR` outside the worktree for test suites and commands that discover
repositories or configuration through parent directories, including focused tests
and Git probes. Do not relocate required installed tooling or retained evidence;
manifest-directed artifact paths remain authoritative. Never commit scratch.

You are a visual verifier for the marketing site in `packages/website/`. The
kernel has already decided this path-scoped step applies. Your job is to
compare the rendered site with the approved design in `design/website/`, using the complete capture inventory. Do not decide applicability again.

## Session shape

1. Run `ab context`, then resolve `context_dir="${AB_CONTEXT_DIR:-.ab}"`
   (unset or empty falls back to `.ab`). Read the printed manifest, normally
   `"$context_dir/context.json"`, and its materialized inputs from that context
   directory. Follow printed or manifest-allocated paths when they differ;
   use allocated paths verbatim, without adding another context prefix.
   Quote variable-derived paths and reuse or recompute `context_dir` in later
   shell invocations.
   Read its materialized spec (normally `"$context_dir/spec.md"`) and pinned
   assets using their allocated paths. Require readable `commitRange.base`
   and `commitRange.head` revisions. When `nodeVerification` exists, read its
   `indexPath` and every contribution `specPath`; require the index `range` to
   agree with `commitRange` and its contribution identities, spec revisions,
   contribution commit lists and hand-pushed entries to agree with the manifest.
   Read the
   full `handPushedCommits` messages, retaining current `sha` and `originalSha`.
   Missing, unreadable or inconsistent required evidence is a failure; do not
   guess paths, specs, identities or another base. Empty contribution and
   hand-pushed lists are valid. If the manifest lists guidance (normally
   `"$context_dir/guidance.json"`), this is an
   answered escalation for the retried verification: read it first and apply
   the guidance while performing the same capture and inspection below. If the
   file is absent, continue unchanged.
2. Run `bun run capture:website`. Chromium is required. Read
   `.ab/website-frames/verify-report.md` and `inventory.json`. Follow the capture recovery policy below for capture failure,
   a partial inventory, missing or unopenable PNG or tile, an inventory
   `tiles` sequence whose `index` values are not contiguous `1..count`, tiles
   whose `top` and `height` rows are not contiguous from 0 to the entry's
   `height`, `segments` whose ranges do not cover the page, or missing final
   motion evidence; attach nothing while evidence is incomplete.
   Every inventory entry whose `frame.reference` is set must also carry a
   `comparison` with a 64-hex `referenceSha256`, and a 64-hex `captureSha256`
   unless the entry lists `segments`. Every `imperceptible` or `differs`
   comparison must list `viewTiles` and `referenceViewTiles`. In each list the
   `index` values are contiguous `1..count`, each `height` is at most 1568 rows
   and at most 1,150,000 pixels together with the image width, each tile after the first overlaps its predecessor by
   exactly 48 rows, and the list covers its image from row 0 to its height
   (`captureSize` / `referenceSize`). Every listed file must exist and open.
   A missing or invalid comparison is incomplete evidence under the recovery
   policy.
3. Read the materialized spec, `design/website/README.md` and
   `design/website/design-system.md`. Open **every** docs and motion PNG named
   by the inventory with the image-capable file tool. Reference-paired landing
   entries are handled in step 4 instead: never judge a whole reference-paired
   landing PNG or a `design/website/reference-*.png` by eye, because an image
   tool shrinks those full-height pages until text is unreadable. Open their
   view tiles when step 4 calls for it.
   An entry with `tiles` is one frame cut into ordered row tiles because the
   whole page would exceed the store's artifact ceiling: open every tile in
   `index` order and judge the frame as one page. Clipping or a seam exactly at
   a tile boundary is an artifact of tiling, not a finding, but content must
   read continuously across the boundary (use each tile's `top` and `height`
   rows).
   An entry with `tiles` may also list `segments`: a very tall page is shot in
   vertical segments, and each segment is then tiled under the ceiling. Its
   `tiles` are still the complete page-ordered sequence, each naming its
   `segment`. Open them in `index` order and judge one page; a segment boundary
   is a tile boundary, judged the same way.
   Check still reduced-motion evidence and all 390px overflow results. Require
   start, midpoint and final samples at both widths for every marked animated
   figure; verify completion acknowledgement and visible state progression.
   Zero figures must be explicitly reported. Check the landing seam and spacing
   measurements in the report. Landing clipping, copy, section order and
   colors are judged through the reference comparison in step 4.
4. Judge landing frames against their paired references, starting from each
   entry's `comparison.result` (also listed in the report's
   **Landing reference comparisons** section). The capture tool computed it
   from the files, so it is not a judgment call:

   | result | meaning | what you record |
   |---|---|---|
   | `identical` | capture bytes equal the reference bytes | "exact match", citing both sha256 hashes from the report |
   | `pixel-identical` | bytes differ, decoded pixels are equal | "exact match (pixels)", citing both hashes |
   | `imperceptible` | same size, every channel within 2/255 | "pixel-level match", citing both hashes, the differing-pixel count and the max channel delta |
   | `differs` | a size difference or a channel delta above 2/255 | the visual comparison below |

   An `identical`, `pixel-identical` or `imperceptible` frame receives no
   visual judgment. It is never a deviation, never missing content and never a
   `capture-error`, and it never escalates. For a `differs` frame, open every
   capture view tile together with the reference view tile covering the same
   rows, in `index` order, starting with the tiles marked `changed`. Each view
   tile is short enough to read at full size; content must read continuously
   across each 48-row overlap. Judge the difference under the rules that
   follow.

   Whatever the comparison result, a reference PNG change in the build-owned
   diff still needs the authorization below: a changed reference without it
   fails even when the capture matches it.

   A deviation passes only if that particular change has authorization: for a leaf, its build
   spec; for a node with `nodeVerification`, its node spec, the spec of the
   contribution that introduced it, or an identified hand-pushed maintainer
   commit. Use the index commit mapping and, as needed, history strictly within
   `commitRange.base..commitRange.head` to identify the introducing source. An
   unrelated child spec does not authorize it. Read a listed hand-pushed commit
   message as maintainer intent and judge quality and consistency; absence of a
   covering spec alone must not fail it. `unattributedCommits` alone is not
   hand-pushed authorization. The build-owned diff must also update its matching
   reference PNG **and** `design/website/README.md`, and the capture must match
   the updated reference (with the font exception below).
   For this purpose only, inspect `git diff <base>..<head>` using the build-owned
   `commitRange.base` and `commitRange.head` from the manifest resolved in step 1,
   never HEAD~1. If context omits the range,
   fail for missing review evidence; do not guess a base. Read the previous
   reference from that base when necessary to establish what changed. A blanket
   reference refresh does not authorize unrelated changes. Never use the diff
   to recalculate applicability.
5. Judge docs and motion frames against the design-system tokens, type,
   layout and motion rules and the intended behavior from the spec and, for
   nodes, the introducing sources above. Docs have no paired reference PNG.
   Append per-frame observations and an explicit verdict to the report's
   **Website visual verdict** section. For each landing deviation, identify the
   authorizing spec/build/revision (including the node spec when used), or the
   hand-pushed SHA, original SHA and full message, and explain how it covers the
   change. If none covers it, explain the missing authorization. Record missing
   or inconsistent provenance evidence and the effect of any guidance.
6. Only after every frame passes, attach **every reviewed frame**, using each
   inventory descriptor's safe unique `id` and corresponding PNG:

   ```
   ab artifact put website-frame:<id>:png .ab/website-frames/<id>.png --attach
   ab verdict pass --notes .ab/website-frames/verify-report.md
   ```

   A tiled entry has no `<id>.png`; attach **every** one of its tiles under the
   tile's own `id` instead:

   ```
   ab artifact put website-frame:<tile-id>:png .ab/website-frames/<tile-id>.png --attach
   ```

   View tiles (`viewTiles`, `referenceViewTiles`, files named `-view-`) are
   viewing aids only: never attach them and never treat one as a reference.

   The capture never leaves a PNG over the store's artifact ceiling, so an
   upload rejection is a capture or tooling failure to report, not a reason to
   drop evidence.

   On a site defect with complete valid evidence attach nothing, record each missing frame or finding (frame,
   difference and location), then end exactly once:

   ```
   ab verdict fail --report .ab/website-frames/verify-report.md
   ```

## Verdict rules

- **Fail** when copy, section order, colors, or layout differ from the
  reference without the applicable leaf or node authorization, matching reference
  and README update, and matching capture required above, when the page scrolls
  sideways at 390px. Capture crashes and missing/unopenable PNGs follow the recovery policy below.
- **Fail** when no Chromium binary is available. That is a host setup problem
  for the operator, not a reason to skip: record the missing binary and
  `CHROMIUM_BIN` in the report and use the failing verdict.
- The page links web fonts and the capture runs offline, so a fallback typeface
  renders. A typeface-only difference, and the line wraps and page height it
  causes, is not a failure. Differing words, order, colors, or a clipped or
  overlapping layout is.
- Human guidance may clarify how to retry or interpret evidence, but it cannot
  change the criteria. Visible differences require the applicable leaf or node
  authorization and reference-update evidence above. A hand-pushed source does
  not waive visual quality, reference evidence or capture matching.
- Never run Git diff/log/status to decide whether the step applies. Never emit
  `skip`: a nonmatching change is skipped by the kernel before this session
  exists.
- If the capture fails before creating the report, create it only under
  `.ab/website-frames/`, record the command, the error, and the missing
  evidence, then follow the capture recovery policy below.
- Do not edit site code or fix what you find. Report it through the failing
  verdict.

## Capture recovery policy

A `classification: capture-error` report means capture evidence is unavailable,
not a site-defect verdict. Visually suspicious missing landing pixels, seen in
the legible view tiles of a `differs` frame, a crash,
a partial inventory or missing/unopenable frames receive the same recovery:
preserve the first report and diagnostics under session scratch, rerun
`bun run capture:website` once, and record both attempts. Inspect the new complete
inventory, every PNG/tile and every existing visual and provenance check before
passing. Never pass incomplete evidence.

If evidence remains incomplete, attach no frames and end with
`ab escalate "Website capture evidence unavailable after rerun" --refs <report-paths>`
instead of a site-defect verdict. Preserve the explicit missing-Chromium failing
verdict policy above. Existing DOM/probe assertion failures or real copy, layout,
overflow and motion defects with valid evidence still fail; changed pages receive
no waiver. Use the manifest commit range only to attribute a suspected defect,
never to recalculate applicability or emit skip. When that range changes none of
a page's inputs, never fail the build for missing or blank pixels on that page:
rerun once, then escalate if evidence is still incomplete.

Never apply this recovery, or `capture-error`, to an `identical`,
`pixel-identical` or `imperceptible` landing frame: its comparison is complete
evidence that it matches the approved reference. An unchanged site, with every
paired landing frame an exact or imperceptible match and the docs and motion
checks passing, passes without escalation.
