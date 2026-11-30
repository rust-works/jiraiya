---
name: release
description: Automates the release process for jiraiya. Use when creating a new release, preparing a version bump, or publishing to GitHub/crates.io. Triggers on terms like "release", "publish", "version bump", "create tag".
---

# Automated Release Skill

This skill performs the complete end-to-end release process for jiraiya, from version bump to verified publication.

## Ground Rules

- **`main` is protected and merges through a merge queue that rebases.** Release preparation goes through a pull request. Never `git push origin main`, never `gh pr merge --admin`.
- **Commit hashes change on merge.** Create the tag only **after** the merge, on the rebased commit found by subject on `origin/main`. Never tag a local commit.
- **One artefact, one commit, one tag.** The crate is versioned in `Cargo.toml` (and `Cargo.lock`), its notes live in `CHANGELOG.md`, and its tag is `vX.Y.Z`.

## Execution Steps

### Phase 1: Preparation

1. **Verify Clean State**
   ```bash
   git status --porcelain
   ```
   Abort if working directory is not clean.

2. **Get the Current Version**
   Read it from `origin/main`, not the local checkout, which may be behind:
   ```bash
   git fetch origin main
   git show origin/main:Cargo.toml | grep -m1 '^version = ' | sed 's/version = "\(.*\)"/\1/'
   ```

3. **Get the Last Release Tag**
   ```bash
   git describe --tags --abbrev=0 --match 'v[0-9]*' origin/main
   ```
   For the first release there is no tag; review the whole history instead.

4. **Analyze Changes Since Last Release**
   ```bash
   git log --oneline vPREV..origin/main
   ```

5. **Determine Version Bump** (see the `version-bump` skill)
   - MAJOR: Breaking changes (removed commands, flags or MCP tools, incompatible JFM changes)
   - MINOR: New features (new commands, flags, MCP tools)
   - PATCH: Bug fixes, docs, refactoring

   For the first release, the version already in `Cargo.toml` (`0.1.0`) is the one to release; skip Step 9.

6. **Cut a Release Branch** from the current `origin/main` (a separate worktree is fine):
   ```bash
   git switch -c release/vX.Y.Z origin/main
   ```

### Phase 2: Documentation & Changelog Review

7. **Check if Docs Need Updates**
   Review documentation for accuracy against new features:
   - `README.md` - Features and examples up to date?
   - `docs/` - Configuration, MCP and JFM guides still accurate?
   - `CLAUDE.md` - AI guidance still relevant?
   - `.claude/skills/` - Skills reflect current workflows (this one included)?

   Update any docs that are outdated before proceeding.

8. **Assemble CHANGELOG.md** from the fragments in `changelog.d/` (see `changelog.d/README.md`)
   - Reconcile the fragments against `git log --oneline vPREV..origin/main`: a commit with a user-visible effect and no fragment (a wrong `Changelog: none` trailer) gets one now.
   - Preview, then write the section:
     ```bash
     python3 scripts/changelog.py collect --version X.Y.Z --dry-run
     python3 scripts/changelog.py collect --version X.Y.Z
     ```
     It adds `## [X.Y.Z] - <today>` under an empty `## [Unreleased]` (sections Added, Changed, Deprecated, Removed, Fixed, Security, CI/CD, Documentation; entries by issue number, `+slug` entries last), updates the links at the bottom (the first release turns `[Unreleased]: .../commits/main` into a compare link from the new tag), and deletes the consumed fragments.
   - Read the rendered section; the release commit is the one place the changelog is edited by hand.

### Phase 3: Version Update

9. **Update Cargo.toml**
   - Change `version = "X.Y.Z"` to the new version (building in Phase 4 refreshes `Cargo.lock`).

### Phase 4: Quality Checks

10. **Run Quality Checks**
    ```bash
    cargo build --release --all-features
    cargo test --all-features
    cargo clippy --all-features --all-targets -- -D warnings
    cargo fmt --all -- --check
    cargo publish --dry-run --all-features
    ```
    Abort if any check fails. `cargo publish --dry-run` packages the crate as crates.io will see it, so a file missing from the package fails here rather than in the release workflow.

### Phase 5: Commit, Pull Request and Merge Queue

11. **Commit the Release**
    ```bash
    git add -A -- Cargo.toml Cargo.lock CHANGELOG.md changelog.d
    git commit -m "$(cat <<'EOF'
    chore(release): prepare release vX.Y.Z

    - Update version from PREV to X.Y.Z
    - Assemble CHANGELOG.md from the changelog.d fragments
    EOF
    )"
    ```
    The subject must keep this exact form: Phase 6 finds the rebased commit by it.

12. **Open the Pull Request and Enqueue It**
    ```bash
    omni-dev git commit message lint origin/main..HEAD
    git push -u origin release/vX.Y.Z
    gh pr create --title "chore(release): prepare release vX.Y.Z" --body "Release preparation."
    gh pr checks --watch
    gh pr merge <PR>        # enqueues; never --admin
    ```

13. **Wait for the Merge**
    ```bash
    gh pr view <PR> --json state,mergeCommit
    ```
    Poll until `state` is `MERGED`. If `main` moved and the branch now conflicts, rebase the branch onto `origin/main`, resolve it, push and enqueue again. If the queue ejects the entry, fix the failing check on the branch and re-enqueue.

### Phase 6: Tag the Rebased Commit

14. **Locate the Commit as It Landed on `main`**
    The dots are escaped because `--grep` takes a regular expression:
    ```bash
    git fetch origin main
    CRATE=$(git log origin/main --format=%H -1 --grep='^chore(release): prepare release vX\.Y\.Z$')
    ```
    Abort if the lookup is empty. If a fix had to land after the release commit, tag the fix's hash instead: it carries the correct files, and the subject lookup would return the original commit.

15. **Create an Annotated Tag on That Commit** (not on `HEAD`)
    ```bash
    git tag -a vX.Y.Z -m "Release version X.Y.Z

    <summary of key changes>
    " "$CRATE"
    ```

16. **Verify the Tagged Commit Before Pushing**
    `release.yml` stops before building when the tag is not `v` + the `Cargo.toml` version (`scripts/check_release_tag.py`), but a pushed tag is public and the other checks here are not in the workflow, so verify locally while a bad tag can still be deleted:
    ```bash
    # On main
    git merge-base --is-ancestor vX.Y.Z origin/main && echo ok

    # Versions at the tag: both must read the new version
    git show vX.Y.Z:Cargo.toml | grep -m1 '^version = '
    python3 scripts/check_release_tag.py vX.Y.Z --manifest <(git show vX.Y.Z:Cargo.toml)   # the workflow's own check
    git show vX.Y.Z:Cargo.lock | grep -A1 '^name = "jiraiya"$'

    # Nothing left under [Unreleased] at the tag: must print nothing
    git show vX.Y.Z:CHANGELOG.md | awk '/^## \[Unreleased\]/{f=1;next} /^## \[/{f=0} /^\[/{f=0} f && NF'
    ```
    On any failure, `git tag -d vX.Y.Z`, fix it in a follow-up pull request and start again from Phase 5. Do not push a bad tag.

17. **Push the Tag**
    ```bash
    git push origin vX.Y.Z
    ```

### Phase 7: Monitor CI Release

18. **Wait for the Release Workflow**
    ```bash
    gh run list --workflow=release.yml --branch=vX.Y.Z --limit=1 --json databaseId,status,conclusion
    ```

19. **Poll Until Complete**
    Loop with 30-second intervals:
    ```bash
    gh run view <run_id> --json status,conclusion
    ```
    - `status: "completed"` + `conclusion: "success"` = Success
    - `status: "completed"` + `conclusion: "failure"` = Failed (show logs)
    - `status: "in_progress"` or `status: "queued"` = Keep polling

20. **On Failure: Show Logs**
    ```bash
    gh run view <run_id> --log-failed
    ```

### Phase 8: Verification

21. **Verify GitHub Release**
    ```bash
    gh release view vX.Y.Z --json assets --jq '.assets[].name'
    ```
    Expect `jiraiya-linux.tar.gz`, `jiraiya-linux-arm64.tar.gz`, `jiraiya-macos-arm64.tar.gz` and `jiraiya-windows.zip`, each holding `jiraiya` and `jiraiya-mcp`, and `SHA256SUMS` listing the four.

    The workflow runs `check-version`, then the four `build-release` legs, then `publish-release`, then `publish-crates`, each only if everything before it succeeded. The legs hand their archives over as workflow artifacts, and `publish-release` creates the release with all of them at once (`gh release create` makes a draft, uploads, then publishes). So a failed leg means **no release and no crate**, not a partial release. After a transient failure (runner outage, network) `gh run rerun <run_id> --failed` re-runs the failed jobs and everything after them. If `publish-release` itself died part-way, delete the leftover draft (`gh release list` shows it as `Draft`; `gh release delete vX.Y.Z --yes`, without `--cleanup-tag`, which would delete the tag too) before re-running. A defect in the code or the workflow needs a patch release, because a re-run uses the tag's commit. Do not continue without every asset.

22. **Verify crates.io Publication**
    ```bash
    cargo search jiraiya --limit 1
    ```

23. **Verify the Released Binary Reports the New Version**
    ```bash
    d=$(mktemp -d)
    gh release download vX.Y.Z --pattern 'jiraiya-macos-arm64.tar.gz' --pattern SHA256SUMS --dir "$d"   # pick the host platform's asset
    (cd "$d" && shasum -a 256 --ignore-missing -c SHA256SUMS)   # the archive: OK
    tar xzf "$d/jiraiya-macos-arm64.tar.gz" -C "$d"
    "$d/jiraiya" --version                         # jiraiya X.Y.Z (<short sha> <date>)
    git rev-parse 'vX.Y.Z^{commit}'                # full SHA; it must start with <short sha>
    ```
    The short SHA's length varies with the machine that built the binary, so compare by prefix.
    Only the host's own asset can be run. Extract each of the others the same way and run `file "$d/jiraiya"` to confirm the architecture its name claims, notably `jiraiya-linux-arm64.tar.gz` (`ELF 64-bit ... ARM aarch64`) against `jiraiya-linux.tar.gz` (`x86-64`).

24. **Report Success**
    Display:
    - The new version
    - GitHub release URL
    - crates.io URL
    - Changelog summary

## Error Handling

| Error                          | Action                                                              |
|--------------------------------|---------------------------------------------------------------------|
| Dirty working directory        | Abort with message to commit/stash changes                          |
| Quality check fails            | Abort with specific failure details                                 |
| Direct push to `main` rejected | Expected: `main` is protected. Use the pull request and merge queue |
| Queue ejects the entry         | Show the failing check, fix on the release branch, re-enqueue       |
| Tag verification fails         | Delete the local tag, fix via a follow-up PR; never push a bad tag  |
| CI workflow fails              | Show failed job logs, suggest fixes                                 |
| Timeout (>15 min)              | Provide manual verification commands                                |

## Polling Configuration

- **Initial delay**: 10 seconds (allow workflow to start)
- **Poll interval**: 30 seconds
- **Timeout**: 15 minutes
- **Max polls**: 30

## CI Workflows Triggered

Pushing a `v*` tag triggers:

| Workflow      | Purpose                                                                        |
|---------------|--------------------------------------------------------------------------------|
| `ci.yml`      | Tests, linting, Windows build (Coverage skips on tags)                         |
| `release.yml` | Tag check, binaries, then the GitHub release, then crates.io (each gates next) |

## Important Notes

- **Do NOT manually run `gh release create`** - CI handles this automatically
- The release workflow creates the GitHub release from the tag, only after every archive is built
- Cross-platform binaries (Linux x86_64 and arm64, macOS arm64, Windows) are built with `--locked` and attached with `SHA256SUMS`
- crates.io publication (`cargo publish --locked`) uses the `CARGO_REGISTRY_TOKEN` repository secret

## Commands Reference

```bash
# Check workflow status
gh run list --workflow=release.yml --limit=5

# Watch workflow in real-time
gh run watch <run_id>

# View workflow logs
gh run view <run_id> --log

# View failed job logs only
gh run view <run_id> --log-failed

# Re-run only the failed jobs on the same tag
gh run rerun <run_id> --failed

# Verify release
gh release view vX.Y.Z

# Check crates.io
cargo search jiraiya --limit 1
```

## Failed Release Recovery

If the release has already been published, keep its tag and commit as a record of the published version. Correct the problem on `main` through a pull request, then prepare a new patch release. Do not blindly revert the branch tip: another commit may have landed since, and a direct push to `main` is rejected. crates.io will not take the same version twice, so a fix always ships as a new version.

If the crate was published and must no longer be selected by Cargo, yank that version:

```bash
cargo yank --version X.Y.Z
```

If the GitHub release itself must go:

```bash
gh release delete vX.Y.Z --yes
```

Delete a tag only when its workflows failed before anything reached crates.io, and then only to push the corrected one:

```bash
git tag -d vX.Y.Z
git push --delete origin vX.Y.Z
```
