"""Tests for check_release_tag.py, and for the release workflow that runs it."""

from __future__ import annotations

import contextlib
import io
import pathlib
import re
import tempfile
import unittest

import check_release_tag as crt

ROOT = pathlib.Path(__file__).resolve().parent.parent


class CheckReleaseTagTests(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)

    def manifest(self, text: str) -> pathlib.Path:
        path = pathlib.Path(self.dir.name) / "Cargo.toml"
        path.write_text(text, encoding="utf-8")
        return path

    def run_main(self, *argv: str) -> tuple[int, str]:
        # Captured, so that a CI run does not read the `::error::` as its own.
        with contextlib.redirect_stdout(io.StringIO()) as out:
            status = crt.main(list(argv))
        return status, out.getvalue()

    def test_a_tag_naming_the_version_passes(self) -> None:
        path = self.manifest('[package]\nname = "jiraiya"\nversion = "0.1.0"\n')
        status, out = self.run_main("v0.1.0", "--manifest", str(path))
        self.assertEqual(status, 0)
        self.assertIn("matches", out)

    def test_a_tag_naming_another_version_fails(self) -> None:
        path = self.manifest('[package]\nversion = "0.1.0"\n')
        status, out = self.run_main("v0.1.1", "--manifest", str(path))
        self.assertEqual(status, 1)
        self.assertIn("::error::", out)
        self.assertIn("'v0.1.0'", out)

    def test_the_v_prefix_is_required(self) -> None:
        path = self.manifest('[package]\nversion = "0.1.0"\n')
        self.assertEqual(self.run_main("0.1.0", "--manifest", str(path))[0], 1)

    def test_a_pre_release_suffix_is_compared_as_written(self) -> None:
        path = self.manifest('[package]\nversion = "1.0.0-rc.1"\n')
        self.assertEqual(self.run_main("v1.0.0-rc.1", "--manifest", str(path))[0], 0)
        self.assertEqual(self.run_main("v1.0.0", "--manifest", str(path))[0], 1)
        self.assertEqual(self.run_main("v1.0.0-rc1", "--manifest", str(path))[0], 1)

    def test_a_workspace_version_is_not_read(self) -> None:
        # Only `[package].version` names the crate; another table's is ignored.
        path = self.manifest('[workspace.package]\nversion = "0.1.0"\n[package]\nname = "x"\n')
        status, out = self.run_main("v0.1.0", "--manifest", str(path))
        self.assertEqual(status, 2)
        self.assertIn("no [package].version", out)

    def test_an_unreadable_manifest_is_exit_status_2(self) -> None:
        status, out = self.run_main("v0.1.0", "--manifest", str(pathlib.Path(self.dir.name) / "nope.toml"))
        self.assertEqual(status, 2)
        self.assertIn("::error::", out)

    def test_an_unparsable_manifest_is_exit_status_2(self) -> None:
        path = self.manifest("[package\nversion = \n")
        self.assertEqual(self.run_main("v0.1.0", "--manifest", str(path))[0], 2)

    def test_the_line_reader_agrees_with_tomllib_on_the_repository_manifest(self) -> None:
        text = crt.DEFAULT_MANIFEST.read_text(encoding="utf-8")
        self.assertEqual(crt.package_version_by_line(text), crt.crate_version(crt.DEFAULT_MANIFEST))

    def test_the_line_reader_reads_only_the_package_table(self) -> None:
        text = (
            '[workspace.package]\nversion = "9.9.9"\n'
            '[package]\nname = "x"\nversion = "0.1.0" # the crate\n'
            '[dependencies]\nversion = "1.0.0"\n'
        )
        self.assertEqual(crt.package_version_by_line(text), "0.1.0")
        self.assertIsNone(crt.package_version_by_line('[dependencies]\nversion = "1"\n'))

    def test_without_tomllib_the_line_reader_is_used(self) -> None:
        path = self.manifest('[package]\nversion = "0.2.0"\n')
        saved = crt.tomllib
        crt.tomllib = None
        self.addCleanup(setattr, crt, "tomllib", saved)
        self.assertEqual(crt.crate_version(path), "0.2.0")
        self.assertEqual(self.run_main("v0.2.0", "--manifest", str(path))[0], 0)

    def test_derive_prints_the_tag_the_manifest_calls_for(self) -> None:
        path = self.manifest('[package]\nversion = "0.3.0-rc.1"\n')
        status, out = self.run_main("--derive", "--manifest", str(path))
        self.assertEqual(status, 0)
        self.assertIn("v0.3.0-rc.1", out)

    def test_derive_still_needs_a_version(self) -> None:
        path = self.manifest('[package]\nname = "x"\n')
        status, out = self.run_main("--derive", "--manifest", str(path))
        self.assertEqual(status, 2)
        self.assertIn("::error::", out)

    def test_exactly_one_of_a_tag_and_derive_is_required(self) -> None:
        # A dropped argument must not turn the check into a pass.
        path = self.manifest('[package]\nversion = "0.1.0"\n')
        for argv in (["--manifest", str(path)], ["v0.1.0", "--derive", "--manifest", str(path)]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as raised:
                    self.run_main(*argv)
                self.assertEqual(raised.exception.code, 2)

    def test_a_tag_after_the_separator_is_never_an_option(self) -> None:
        # The workflow passes the dispatch input after `--`, so `--derive`
        # given as a tag is checked (and fails) rather than switching modes.
        path = self.manifest('[package]\nversion = "0.1.0"\n')
        self.assertEqual(self.run_main("--manifest", str(path), "--", "--derive")[0], 1)
        self.assertEqual(self.run_main("--manifest", str(path), "--", "v0.1.0")[0], 0)

    def test_the_repository_manifest_has_a_version(self) -> None:
        version = crt.crate_version(crt.DEFAULT_MANIFEST)
        self.assertRegex(version, r"^\d+\.\d+\.\d+")
        self.assertEqual(self.run_main(crt.expected_tag(version))[0], 0)


# The only condition under which release.yml may publish: a pushed `v*` tag.
PUBLISH_GUARD = "github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"
PUBLISH_JOBS = ("publish-release", "publish-crates")


class ReleaseWorkflowTests(unittest.TestCase):
    """The ordering and safety properties of release.yml (issues 158, 213, 857 and 858)."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        cls.jobs = cls.split_jobs(cls.text)
        cls.on = cls.text.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        # The workflow without its comment lines, which name what the code must not do.
        cls.code = "\n".join(line for line in cls.text.splitlines() if not line.lstrip().startswith("#"))

    @staticmethod
    def split_jobs(text: str) -> dict[str, str]:
        """Each top-level job's id mapped to its block of lines."""
        body = text.split("\njobs:\n", 1)[1]
        jobs: dict[str, str] = {}
        current = None
        for line in body.splitlines():
            match = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
            if match:
                current = match.group(1)
                jobs[current] = ""
            elif current is not None:
                jobs[current] += line + "\n"
        return jobs

    def job_code(self, job: str) -> str:
        """A job's block without comment lines, including those that introduce the next job."""
        lines = self.jobs[job].splitlines()
        return "".join(line + "\n" for line in lines if line.strip() and not line.lstrip().startswith("#"))

    def needs(self, job: str) -> str:
        match = re.search(r"^    needs:\s*(.+)$", self.jobs[job], re.MULTILINE)
        self.assertIsNotNone(match, f"{job} has no needs")
        return match.group(1).strip()

    def test_the_jobs_run_as_a_chain(self) -> None:
        self.assertNotIn("needs:", self.jobs["check-version"])
        self.assertEqual(self.needs("build-release"), "check-version")
        self.assertEqual(self.needs("check-crate"), "check-version")
        self.assertEqual(self.needs("publish-release"), "[build-release, check-crate]")
        self.assertEqual(self.needs("publish-crates"), "publish-release")

    def job_if(self, job: str) -> str | None:
        match = re.search(r"^    if:\s*(.+)$", self.jobs[job], re.MULTILINE)
        return match.group(1).strip() if match else None

    def test_the_tag_is_checked_before_building(self) -> None:
        self.assertIn("scripts/check_release_tag.py", self.jobs["check-version"])

    def test_the_triggers_are_a_tag_push_and_the_two_dry_runs(self) -> None:
        triggers = re.findall(r"(?m)^  ([a-z_]+):", self.on)
        self.assertEqual(triggers, ["push", "workflow_dispatch", "pull_request"])
        # A push publishes only from a tag; a branch push would bypass nothing,
        # but it is not a release either.
        self.assertRegex(self.on, r"(?m)^  push:\n    tags:\n      - 'v\*'\n  workflow_dispatch:")
        # `pull_request_target` would hand a fork's pull request the secrets.
        self.assertNotIn("pull_request_target", self.code)
        paths = re.findall(r"(?m)^      - '([^']+)'$", self.on.split("  pull_request:", 1)[1])
        self.assertEqual(
            paths,
            [".github/workflows/release.yml", "scripts/check_release_tag.py", "scripts/check_glibc_floor.py"],
        )

    def test_only_a_pushed_v_tag_publishes(self) -> None:
        for job in PUBLISH_JOBS:
            with self.subTest(job=job):
                self.assertEqual(self.job_if(job), PUBLISH_GUARD)

    def test_a_dry_run_runs_every_check_and_build(self) -> None:
        # No job-level condition on the jobs a dry run is for, so a dispatch or
        # pull request runs them exactly as a tag push does.
        self.assertEqual(set(self.jobs), {"check-version", "check-crate", "build-release", *PUBLISH_JOBS})
        for job in ("check-version", "check-crate", "build-release"):
            with self.subTest(job=job):
                self.assertIsNone(self.job_if(job))

    def test_the_only_secret_is_the_release_job_s_github_token(self) -> None:
        # No stored registry token: `secrets.`, `secrets[...]`, `toJSON(secrets)`
        # and `secrets: inherit` would all show up here.
        self.assertEqual(re.findall(r"\bsecrets\b\S*", self.code), ["secrets.GITHUB_TOKEN"])
        self.assertIn("secrets.GITHUB_TOKEN", self.job_code("publish-release"))

    def test_the_crate_is_published_with_trusted_publishing(self) -> None:
        publish = self.job_code("publish-crates")
        # Job-level permissions replace the workflow's, so both are spelled out.
        self.assertIn("    permissions:\n      contents: read\n      id-token: write\n    steps:\n", publish)
        self.assertIn(
            "    - name: Authenticate with crates.io\n"
            "      id: auth\n"
            "      uses: rust-lang/crates-io-auth-action@v1\n"
            "    - name: Publish\n"
            "      env:\n"
            "        CARGO_REGISTRY_TOKEN: ${{ steps.auth.outputs.token }}\n"
            "      run: cargo publish --locked --no-verify\n",
            publish,
        )
        # The short-lived token is the only value cargo is ever given.
        self.assertEqual(self.code.count("CARGO_REGISTRY_TOKEN"), 1)
        # The trusted publisher on crates.io names no environment.
        self.assertNotIn("environment:", publish)

    def test_only_publish_crates_can_request_an_oidc_token(self) -> None:
        self.assertEqual(self.code.count("id-token"), 1)
        self.assertIn("id-token: write", self.job_code("publish-crates"))
        self.assertNotIn("write-all", self.code)

    def test_the_publish_job_builds_nothing(self) -> None:
        # A build would run dependencies' build scripts and procedural macros in
        # a job that can publish. The one command it runs packages and uploads.
        runs = re.findall(r"(?m)^[\s-]*run:\s*(.+)$", self.job_code("publish-crates"))
        self.assertEqual(runs, ["cargo publish --locked --no-verify"])

    def test_a_dispatch_never_offers_a_publish_switch(self) -> None:
        dispatch = self.on.split("  workflow_dispatch:", 1)[1].split("\n  pull_request:", 1)[0]
        self.assertEqual(re.findall(r"(?m)^      ([a-z_]+):", dispatch), ["tag"])
        self.assertNotIn("dry_run", self.code)

    def test_the_tag_input_reaches_the_shell_only_through_the_environment(self) -> None:
        # `${{ inputs.tag }}` inside `run:` would be a script injection.
        uses = re.findall(r"(?m)^(.*)\$\{\{\s*(?:inputs|github\.event\.inputs)\.tag\s*\}\}", self.text)
        self.assertEqual([line.strip() for line in uses], ["INPUT_TAG:"])

    def test_the_pushed_tag_is_checked_and_a_dry_run_derives_or_checks_its_input(self) -> None:
        check = self.jobs["check-version"]
        self.assertIn('if [ "$GITHUB_EVENT_NAME" = push ]; then\n'
                      '          python3 scripts/check_release_tag.py -- "$GITHUB_REF_NAME"\n', check)
        self.assertIn('python3 scripts/check_release_tag.py -- "$INPUT_TAG"', check)
        self.assertIn("python3 scripts/check_release_tag.py --derive", check)

    def test_a_tag_run_is_never_cancelled(self) -> None:
        # Not by itself, and not by a dry run dispatched on the same tag ref,
        # which the event in the group keeps in a group of its own.
        self.assertIn("cancel-in-progress: ${{ github.event_name != 'push' }}", self.text)
        self.assertIn("group: ${{ github.workflow }}-${{ github.event_name }}-${{ github.ref }}", self.text)

    def test_only_publish_release_can_write(self) -> None:
        self.assertRegex(self.text, r"(?m)^permissions:\n  contents: read$")
        writers = [job for job, block in self.jobs.items() if "contents: write" in block]
        self.assertEqual(writers, ["publish-release"])

    def test_the_build_legs_create_no_release(self) -> None:
        build = self.jobs["build-release"]
        self.assertNotIn("gh release", build)
        self.assertIn("actions/upload-artifact@", build)
        self.assertIn("gh release create", self.jobs["publish-release"])

    def test_no_archived_release_action_is_used(self) -> None:
        for action in ("actions/create-release", "actions/upload-release-asset"):
            self.assertNotIn(action, self.text)

    def test_the_crate_is_packaged_before_the_release_is_created(self) -> None:
        # With its build: `publish-crates` relies on this one and does not repeat it.
        self.assertRegex(self.job_code("check-crate"), r"(?m)^      run: cargo publish --locked --dry-run$")
        self.assertEqual(self.code.count("--no-verify"), 1)

    def test_builds_and_publishes_are_locked(self) -> None:
        # Every such command is a one-line `run:`; comments mention them too.
        commands = re.findall(r"(?m)^\s*run: (cargo (?:build|publish)\b.*)$", self.text)
        self.assertEqual(len(commands), 3, commands)
        for command in commands:
            self.assertIn("--locked", command, command)

    def test_every_archive_is_required_before_publishing(self) -> None:
        names = re.findall(r"archive-name:\s*(\S+)", self.jobs["build-release"])
        self.assertEqual(len(names), 4)
        publish = self.jobs["publish-release"]
        for name in names:
            self.assertGreaterEqual(publish.count(name), 2, f"{name} not checked and attached")
        self.assertIn("SHA256SUMS", publish)


if __name__ == "__main__":
    unittest.main()
