# Changelog fragments

Pull requests do not edit `CHANGELOG.md`. Each one adds its own file here
instead, and the release assembles the files into the changelog with
`scripts/changelog.py collect`. Two pull requests that each add a fragment
never touch the same file, so they never conflict, and a fragment cannot land
inside a section a release has already closed.

## Adding a fragment

A fragment is `changelog.d/<id>.<type>[.<n>].md`:

| Part     | Meaning                                                                                       |
|----------|-----------------------------------------------------------------------------------------------|
| `<id>`   | the issue number (`42`), or `+<slug>` (`+fix-typo`) for a pull request with no issue          |
| `<type>` | the section: `added`, `changed`, `deprecated`, `removed`, `fixed`, `security`, `ci` or `docs` |
| `<n>`    | optional positive integer for a second entry of the same id and type (`42.fixed.2.md`)        |

`ci` renders as `### CI/CD` and `docs` as `### Documentation`; the others as
their Keep a Changelog headings.

The file body is the entry exactly as it reads in the changelog: one bullet
(`- `) with the bold lead-in and the prose, and any continuation or nested
bullet indented two spaces. No section heading (the type is the section) and
no blank lines.

```markdown
- **`jira read` keeps a table's column widths** ([#42](https://github.com/rust-works/jiraiya/issues/42)): ...
```

A follow-up that corrects an entry not yet released edits **that pull
request's fragment**, so it conflicts with nothing.

## What CI checks

The `Changelog` check (`.github/workflows/changelog.yml`) runs:

- `python3 scripts/changelog.py check`: every fragment's name, type and body.
  Anything in this directory other than `README.md` that is not a valid
  fragment fails, so a typo (`42.chnaged.md`) cannot silently drop an entry at
  release.
- `python3 scripts/changelog.py check-pr` on a pull request, against the merge
  base:
  - it must add, edit or rename a fragment;
  - it must not edit `CHANGELOG.md` directly;
  - a release must consume every fragment.

  On a merge-queue entry only the last two run (`check-pr --queue`): a rebase
  cannot change which files a pull request adds, but it can bring in a fragment
  that merged while a release was waiting in the queue.

Run it locally before pushing:

```bash
python3 scripts/changelog.py check-pr --base origin/main
```

The script's own tests run with
`python3 -m unittest discover -s scripts -p 'test_*.py'`.

### Waivers

Waivers are commit trailers, in the last paragraph of any commit on the branch:

| Trailer                              | Waives                                                                                    |
|--------------------------------------|-------------------------------------------------------------------------------------------|
| `Changelog: none <reason>`           | the fragment requirement, for a change with no user-visible effect (docs, CI, a refactor) |
| `Changelog: amend-released <reason>` | the direct-edit rule and the fragment requirement, to correct a published section         |

`amend-released` covers published sections only: an edit under `[Unreleased]`
still fails. Pull requests opened by a bot (Dependabot) are waived. A release
pull request is recognised by the new `## [X.Y.Z]` section it adds to
`CHANGELOG.md`, never by its title; it waives the fragment requirement.

## Releasing

```bash
python3 scripts/changelog.py collect --version X.Y.Z --dry-run
python3 scripts/changelog.py collect --version X.Y.Z
```

`collect` renders `## [X.Y.Z] - DATE` with its sections in the order above,
entries by ascending issue number (`+slug` entries last), updates the
`[Unreleased]` / `[X.Y.Z]` links and deletes the consumed fragments. Before
the first release the footer reads `[Unreleased]: .../commits/main`; the first
`collect` turns it into a compare link from the new tag.

Anything already under `## [Unreleased]` when `collect` runs is carried into
the new section verbatim, **after** the fragment sections.
