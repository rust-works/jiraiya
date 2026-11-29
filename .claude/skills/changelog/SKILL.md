---
name: changelog
description: Writes changelog fragments (changelog.d/) following Keep a Changelog format, and assembles CHANGELOG.md from them at release time. Use when adding changelog entries, documenting changes, updating release notes, or preparing for a release. Triggers on terms like "changelog", "changelog fragment", "document changes", "release notes", "what changed".
---

# Changelog Management Skill

Pull requests never edit `CHANGELOG.md`. Each one adds a **fragment** file, and
the release assembles the fragments into the changelog with
`scripts/changelog.py collect`. The full contributor guide is
[`changelog.d/README.md`](../../../changelog.d/README.md).

## Adding an entry

Create one file per entry: `changelog.d/<id>.<type>[.<n>].md`.

- `<id>`: the issue number, or `+<slug>` for a pull request with no issue.
- `<type>`: the section the entry goes in.
- `<n>`: optional, for a second entry with the same id and type (`42.fixed.2.md`).

| Type         | Section           | Use for                                      |
|--------------|-------------------|----------------------------------------------|
| `added`      | **Added**         | New features                                 |
| `changed`    | **Changed**       | Changes in existing functionality            |
| `deprecated` | **Deprecated**    | Soon-to-be removed features                  |
| `removed`    | **Removed**       | Now removed features                         |
| `fixed`      | **Fixed**         | Bug fixes                                    |
| `security`   | **Security**      | Vulnerability fixes                          |
| `ci`         | **CI/CD**         | Workflow, release and build-pipeline changes |
| `docs`       | **Documentation** | Documentation-only changes worth announcing  |

## Entry format

The file body is the entry exactly as it reads in the changelog: one bullet with
a bold lead-in, the issue link, then the prose. Continuation lines and nested
bullets are indented two spaces. No heading (the type is the section) and no
blank lines.

```markdown
- **`jira read` keeps a table's column widths** ([#42](https://github.com/rust-works/jiraiya/issues/42)): a JFM table read from an issue ...
```

Bad:

```markdown
### Fixed
- fixed tables
```

To correct an entry that has not been released yet, edit that pull request's
fragment rather than adding another.

## Checking

```bash
python3 scripts/changelog.py check                          # every fragment is valid
python3 scripts/changelog.py check-pr --base origin/main    # this branch carries what CI requires
```

The `Changelog` CI check runs both. A change with no user-visible effect (docs,
CI, a refactor) carries a `Changelog: none <reason>` commit trailer instead of a
fragment. Correcting an already published section is the one direct edit to a
changelog, and needs a `Changelog: amend-released <reason>` trailer. Trailers go
in the last paragraph of a commit message.

## Releasing

```bash
python3 scripts/changelog.py collect --version X.Y.Z --dry-run
python3 scripts/changelog.py collect --version X.Y.Z
```

`collect` writes `## [X.Y.Z] - <today>` with the sections in the order above and
entries by issue number, updates the `[Unreleased]` / `[X.Y.Z]` links (before the
first release the footer is `[Unreleased]: .../commits/main`), carries any text
under `[Unreleased]` into the section verbatim, and deletes the fragments it
consumed. Reconcile the fragments against the log first:

```bash
git log --oneline $(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || git rev-list --max-parents=0 HEAD | tail -1)..origin/main
ls changelog.d/
```

See the [release skill](../release/SKILL.md) for the whole release flow.
