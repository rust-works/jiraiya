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
- **No tag without a trusted publisher.** crates.io must already trust `release.yml` (see [Trusted Publishing](#trusted-publishing)). Without that, `publish-crates` fails after the GitHub release is public.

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

12. **Open the Pull Request, Dry-Run the Release Workflow, and Enqueue It**
    ```bash
    omni-dev git commit message lint origin/main..HEAD
    git push -u origin release/vX.Y.Z
    gh pr create --title "chore(release): prepare release vX.Y.Z" --body "Release preparation."
    gh pr checks --watch
    ```
    Before enqueueing, dry-run `release.yml` on the release branch. It checks `vX.Y.Z` against the branch's `Cargo.toml`, builds the four archives and runs the crate package check. It cannot publish: `publish-release` and `publish-crates` run only for a pushed `v*` tag, and the dispatch has no switch to change that.
    ```bash
    since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    gh workflow run release.yml --ref release/vX.Y.Z -f tag=vX.Y.Z
    # The run takes a few seconds to appear; repeat until this prints an id.
    # Without the time filter it can return an earlier dry run of the branch.
    gh run list --workflow=release.yml --branch=release/vX.Y.Z --event=workflow_dispatch --limit=5 \
      --json databaseId,createdAt --jq "[.[] | select(.createdAt >= \"$since\")] | .[0].databaseId // empty"
    gh run watch <run_id> --exit-status   # every job succeeds; the two publish jobs are skipped
    ```
    A failure here is fixed on the release branch, before any tag exists. Then enqueue:
    ```bash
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
    First make sure the trusted publisher is configured (see [Trusted Publishing](#trusted-publishing)). It cannot be read without a crates.io login, so unless an earlier release was published through it and nothing has changed since, ask a crate owner to confirm it, and wait for the answer. No dry run exercises it.
    ```bash
    git push origin vX.Y.Z
    ```

### Phase 7: Monitor CI Release

18. **Wait for the Release Workflow**
    ```bash
    gh run list --workflow=release.yml --branch=vX.Y.Z --event=push --limit=1 --json databaseId,status,conclusion
    ```
    `--event=push` matters: `release.yml` can also be dispatched as a dry run, including on a tag ref, and a dry run never publishes.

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

    The workflow runs `check-version`, then the four `build-release` legs alongside `check-crate` (`cargo publish --locked --dry-run`), then `publish-release`, then `publish-crates`, each only if everything before it succeeded. The legs hand their archives over as workflow artifacts, and `publish-release` creates the release with all of them at once (`gh release create` makes a draft, uploads, then publishes). So a failed leg or crate check means **no release and no crate**, not a partial release. After a transient failure (runner outage, network) `gh run rerun <run_id> --failed` re-runs the failed jobs and everything after them; a re-run of `publish-release` first deletes any draft for the tag that an earlier attempt left behind. A defect in the code or the workflow needs a patch release, because a re-run uses the tag's commit. Do not continue without every asset.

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
| `publish-crates` fails         | The GitHub release already exists: see Failed Release Recovery      |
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
| `release.yml` | Tag and crate checks, binaries, then the GitHub release, then crates.io        |

`release.yml` also runs as a **dry run**, which never publishes. Both publish jobs carry `if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')`, which `scripts/test_check_release_tag.py` pins.

| Trigger                                                      | Runs                                                                         |
|--------------------------------------------------------------|------------------------------------------------------------------------------|
| `gh workflow run release.yml --ref <branch> [-f tag=vX.Y.Z]` | Tag check (the given tag, or derived from `Cargo.toml`), builds, crate check |
| A pull request changing `release.yml` or the scripts it runs | The same, with the tag derived from `Cargo.toml`                             |

## Important Notes

- **Do NOT manually run `gh release create`** - CI handles this automatically
- The release workflow creates the GitHub release from the tag, only after every archive is built
- Cross-platform binaries (Linux x86_64 and arm64, macOS arm64, Windows) are built with `--locked` and attached with `SHA256SUMS`
- crates.io publication (`cargo publish --locked --no-verify`) uses Trusted Publishing; no registry token is stored (below)

## Trusted Publishing

`publish-crates` authenticates with [Trusted Publishing](https://crates.io/docs/trusted-publishing). `rust-lang/crates-io-auth-action` exchanges the job's GitHub OIDC identity for a crates.io token that lasts 30 minutes, and revokes it when the job ends. The workflow reads no registry secret.

A crate owner has to configure this on crates.io **before the next tag**, under the `jiraiya` crate's Settings, Trusted Publishing, Add (publisher GitHub):

| Field             | Value         |
|-------------------|---------------|
| Repository owner  | `rust-works`  |
| Repository name   | `jiraiya`     |
| Workflow filename | `release.yml` |
| Environment name  | leave empty   |

crates.io matches these against the run, so renaming `release.yml`, moving or renaming the repository, or giving `publish-crates` an `environment:` means changing the setting at the same time.

`publish-crates` does not build the crate (`--no-verify`). The build is `check-crate`'s, from the same commit earlier in the run, so no dependency's build script or procedural macro runs in the job that can publish.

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

# Dry-run the release workflow on a branch (never publishes)
gh workflow run release.yml --ref <branch> -f tag=vX.Y.Z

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

Delete a tag only when its workflows failed before **anything** was published: no GitHub release (a leftover draft does not count) and no crate. Then delete it only to push the corrected one. Once the release exists, its archives are public under that tag, and moving the tag would make them disagree with it.

```bash
git tag -d vX.Y.Z
git push --delete origin vX.Y.Z
```

### `publish-crates` Failed After the GitHub Release Exists

`publish-crates` is the last job, so when it fails the GitHub release is already public, with every archive, and usually crates.io has no `X.Y.Z`. `cargo install jiraiya` keeps getting the previous version until this is resolved. Read the failure first, and note which step failed:

```bash
gh run view <run_id> --log-failed
```

Then act on the cause:

| Step and message in the log                                                                                                                                                                             | Action                                                                                                                                                                                        |
|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Any step: network error, timeout, crates.io 5xx or outage (including `Failed to load OIDC key set`)                                                                                                     | `gh run rerun <run_id> --failed`                                                                                                                                                              |
| `Authenticate with crates.io`, status 400: `No Trusted Publishing config found`, or the config `does not match` the workflow filename, environment or repository owner ID, or `requires an environment` | A crate owner adds or corrects the trusted publisher ([Trusted Publishing](#trusted-publishing); for an owner ID mismatch, delete it and add it again), then `gh run rerun <run_id> --failed` |
| `Publish`, `403`: `The provided access token is not valid for crate`                                                                                                                                    | The `jiraiya` crate lacks the trusted publisher (another crate names this workflow): add it, then `gh run rerun <run_id> --failed`                                                            |
| `Publish`, `401`/`403`: `Invalid authentication token` or another refusal of the token                                                                                                                  | `gh run rerun <run_id> --failed`, which gets a new token. If it repeats, publish by hand                                                                                                      |
| `Authenticate with crates.io`: `Please ensure the 'id-token' permission is set to 'write'`, or the action itself cannot run                                                                             | A re-run uses the same workflow file: publish by hand, then fix `release.yml` on `main`. If the action failed to download or GitHub's OIDC service was down, re-run instead                   |
| The version already exists on crates.io                                                                                                                                                                 | Check where the existing crate came from (below)                                                                                                                                              |
| The post step only: `Failed to revoke token`, after `Publish` succeeded                                                                                                                                 | The crate is published: do not re-run. The token expires by itself within 30 minutes. Continue with Phase 8                                                                                   |
| `Publish`: cargo cannot package the crate, or crates.io rejects the package itself                                                                                                                      | A patch release (below)                                                                                                                                                                       |

`gh run rerun <run_id> --failed` re-runs only `publish-crates`, because `publish-release` succeeded. It uses the tag's commit and workflow, so a change to `release.yml` on `main` has no effect on it. It authenticates afresh, and crates.io applies the trusted publisher as it is now, so a corrected setting takes effect. It uploads without building, relying on the `check-crate` result from the original run. GitHub allows re-runs for 30 days after the run.

**Publishing by hand.** When a re-run is no longer possible, or cannot authenticate, publish from the tag, in a clean checkout of it, with a crates.io token of your own (scope `publish-update`):

```bash
git worktree add --detach "$HOME/wrk/work-trees/jiraiya/vX.Y.Z" vX.Y.Z
cd "$HOME/wrk/work-trees/jiraiya/vX.Y.Z" && cargo publish --locked
```

crates.io refuses a token of your own (`can only be published using Trusted Publishing`) if the crate's settings require Trusted Publishing. A crate owner has to turn that requirement off for the publish, and back on afterwards.

**The version already exists.** This can happen when an earlier attempt uploaded the crate and then reported a failure. The crate records the commit it was packaged from, so compare that commit with the tag:

```bash
curl -sL https://static.crates.io/crates/jiraiya/jiraiya-X.Y.Z.crate | tar xzO jiraiya-X.Y.Z/.cargo_vcs_info.json
git rev-parse 'vX.Y.Z^{commit}'
```

The same SHA means the crate and the release match: nothing more to do. A different SHA means crates.io holds a different `X.Y.Z` from the one the archives were built from. Treat that as a defect.

**A defect: a patch release.** crates.io never takes `X.Y.Z` again, so the fix is a new version. Keep the tag, because its archives are public.

1. If a wrong crate was published, yank it (`cargo yank --version X.Y.Z`).
2. Edit the GitHub release notes to say that `X.Y.Z` has no crate, or has a different one, and to point at the patch release. If no one should download the archives, delete the release instead (`gh release delete vX.Y.Z --yes`; never `--cleanup-tag`).
3. Fix the cause on `main` through a pull request, and release `X.Y.(Z+1)` from Phase 1.

### Why the Crate Is Published Last

jiraiya issue 213 weighed publishing the crate before the GitHub release, which would leave nothing public when `publish-crates` fails, and kept this order:

- A crates.io version is permanent: it can be yanked but never replaced or reused. A GitHub release can still be edited or deleted. The irreversible step should be the last one, after everything that can be undone has succeeded.
- Swapping the order only swaps one half-published state (a release with no crate) for the other (a crate with no archives). The failures that are likely here (authentication, network, crates.io outage) are repaired by re-running the one job either way, after correcting the trusted publisher if that was the cause.
- `check-crate` already runs `cargo publish --locked --dry-run` before the release exists, and its build is the one `publish-crates` relies on. The dry run of Phase 5 runs it on the release branch before the tag does. What neither can see is crates.io itself (an existing version, the trusted publisher), and the steps above cover that.
