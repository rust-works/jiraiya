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

    def test_the_repository_manifest_has_a_version(self) -> None:
        version = crt.crate_version(crt.DEFAULT_MANIFEST)
        self.assertRegex(version, r"^\d+\.\d+\.\d+")
        self.assertEqual(self.run_main(crt.expected_tag(version))[0], 0)


class ReleaseWorkflowTests(unittest.TestCase):
    """The ordering and safety properties of release.yml that issue 158 fixed."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        cls.jobs = cls.split_jobs(cls.text)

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

    def test_the_tag_is_checked_before_building(self) -> None:
        self.assertIn("scripts/check_release_tag.py", self.jobs["check-version"])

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
        self.assertIn("cargo publish --locked --dry-run", self.jobs["check-crate"])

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
