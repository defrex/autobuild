# Canonical skills

Each `skills/<role>/SKILL.md` is the default skill Autobuild ships for one role.
`ab init` vendors it into a repository as `.agents/skills/ab-<role>/SKILL.md`, where teams can customize it.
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

`cargo test` (`canonical_skills_are_merge_friendly` in `src/skills.rs`) enforces the merge note and the customization slot.
