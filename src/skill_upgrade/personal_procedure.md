Upgrade your personal Autobuild skills to the defaults shipped with `ab` {{VERSION}} (ADR 017, ADR 023).

- Embedded defaults fingerprint: `{{FINGERPRINT}}`
- Affected skills: {{ROLES}}
- Skills directory: `{{SKILLS_DIR}}`

This setup is personal: its skills live in `{{SKILLS_DIR}}`, which Git ignores.
Ignored files cannot ship through a build, so personal skills upgrade locally, by you, in the main checkout.
Autobuild makes no automatic edit and files no ticket, build, commit or PR for them.
The runtime keeps loading the current skills until you upgrade them.

## Upgrade

1. Run `ab skills upgrade`.
   It works from the main checkout or any build worktree and always targets `{{SKILLS_DIR}}`.
   It merges the new defaults into your skills and exits non-zero when any file is `conflicted` or `blocked`.
2. `blocked` files are operator-fixable (unsafe paths, I/O errors, unresolved or corrupt evidence): fix the cause and rerun.
3. Resolve each `conflicted` file as below, then rerun `ab skills upgrade`.
4. Run `ab skills upgrade --check`; it passes once every skill is merged and every resolution validates.

Ask the Director (or any agent) for help with conflicts; it follows these same steps in the main checkout.

## Resolving conflicts

For each conflicted `ab-<role>/<file>`:

1. Read its inputs from the report paths: `local` (your skill before the upgrade), `base` (the old baseline; three-way only), `incoming` (the new default), and `conflict` / `diff3` (the merge with conflict markers).
2. Write the resolution to `live_path`.
   Start from the merge in `conflict` and change text only inside its conflict hunks, or after a `## Repository Customizations` heading that sits in a clean (non-conflicted) segment of the merge.
   An intact heading that appears only inside a conflict hunk gives no such exemption.
   Leave no conflict markers.
3. Keep your intent, and adopt the upstream (incoming) text wherever it does not contradict it.
4. Moving a hunk's policy into `## Repository Customizations` is welcome when it makes the next merge cleaner.
   Never move clean-merged text out of the upstream sections: that is a removal outside the hunks and `ab skills upgrade --check` fails it.
5. Two-way conflicts (no `base`; there was no baseline yet): compare `local` with `incoming` directly to tell your deliberate edits from older default text.
   When unsure, keep your text.
6. Rerun `ab skills upgrade`.
   It validates the resolution, advances the baseline to the embedded default, and retires the evidence.
   If your resolution keeps the file byte-identical to `local`, the rerun cannot tell it from an untouched conflict: first copy `incoming` to `pristine_path`, then rerun.
7. Run `ab skills upgrade --check`.

## Keep your local state

- Never hand-edit or delete records under `.autobuild/skills-upgrade/`; they are the evidence `--check` validates your resolutions against.
- Back up `.autobuild/autobuild.toml`, `.autobuild/local.toml`, `{{SKILLS_DIR}}` and `.autobuild/skills-upgrade/` before deleting `.autobuild/`: Git cannot restore them.

## Optional checkout role conversion

Only when requested, run `ab skills upgrade --migrate-roles --plan` separately. Check equivalence before dropping `--plan`. Apply in the ignored personal setup. Retry after interruption or restore with `ab skills upgrade --rollback-roles`. Restart after applying or restoring.
