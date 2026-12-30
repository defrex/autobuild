# Canonical skills

Autobuild ships two kinds of skill, and `ab init` vendors both into the selected layout's skills directory (`.autobuild/skills/` personal, `.agents/skills/` shared) with a pristine baseline in its `.ab-pristine/`, where users can customize them:

- **Role skills.** Each `skills/<role>/SKILL.md` is the default skill for one role in `ALL_ROLES`, vendored as `ab-<role>/SKILL.md` in that directory.
  A role skill is a single `SKILL.md`.
- **Non-role reference skills.** Each `skills/<name>/` listed in `NON_ROLE_SKILLS` (`skills/guide/`, vendored as `ab-guide`, and `skills/tickets/`, vendored as `ab-tickets`) is a `SKILL.md` plus optional `references/*.md`.
  Every file must also be listed in `non_role_skill_files` in `src/skills.rs`; a test compares that list with this directory.
  These skills are distributed, upgraded and linked like role skills, but they are never actors: `ab spawn`, `[roles.*]` and runner overrides reject them.

This README is not a skill and is never installed.

## Authoring rules

Skill upgrades three-way merge each vendored skill with `git merge-file` ([ADR 017](../docs/decisions/017-skill-upgrades.md) §3).
That merge is line-based, so keep every canonical skill merge-friendly:

- **One sentence per line.**
  In a list item, put each further sentence on its own line, indented to the item's text.
- **Keep the merge note** (the HTML comment) as the first line after the frontmatter.
- **Keep headings stable.**
  Renaming or moving a section conflicts with every repository that edited it.
- **Never edit the body of `## Repository Customizations`, and keep it the last section.**
  Repositories put their policy there, and it takes precedence over the defaults above it.
- **Prefer small line-level edits** over wholesale rewrites, especially in sections repositories commonly customize.
- **Stay repo-agnostic.**
  Product skills must not encode any one repository's tracker, labels, verify commands, branches, or merge policy.

A non-role skill's `SKILL.md` follows the same rules, with "for this skill" instead of "for this role" in the `## Repository Customizations` placeholder.
Its `references/*.md` files are loaded on demand, so keep `SKILL.md` short and route to them from a table.
Each reference file:

- **Opens with the reference merge note** on line 1, which points readers at the `SKILL.md` customization slot.
- **Has no `## Repository Customizations` section** of its own.
- **Uses only these fence languages**, which tests ground against the real binary:
  - `toml-shop`, `toml-shop-binding` and `toml-private` each occur once in the cookbook. Doctor and live profile tests load the portable team with both bindings. Keep the four offline `toml-profile` blocks separate.
  - `toml`: a complete, valid, warning-free `autobuild.toml`;
  - `sh`: every line starting with `ab ` must parse with the real CLI (one simple command per line; `<placeholders>` are filled with sample values);
  - `toml-1x` and `sh-1x`: Autobuild 1.x examples that 2.0 must reject or warn about;
  - `markdown`: example `## Repository Customizations` content (not checked).

The fence rules apply to every file of every non-role skill, including its `SKILL.md`.
`cargo test` (`canonical_skills_are_merge_friendly` in `src/skills.rs`) enforces the merge notes and the customization slot; the `guide_*` tests there enforce the fence rules.
