#!/usr/bin/env python3
"""Fail unless a release tag names the version in `Cargo.toml`.

The release workflow runs on any pushed `v*` tag. A tag that does not match
the crate's version would build archives labelled with one version and publish
the crate under another, so the workflow runs this before it builds anything:

    python3 scripts/check_release_tag.py v0.1.0

The tag must be exactly `v` followed by `[package].version`; a pre-release or
build suffix is compared as written, not normalised.

A dry run of the workflow has no tag to check. `--derive` instead prints the
tag a release of the current `Cargo.toml` would carry, and still fails when the
manifest has no version:

    python3 scripts/check_release_tag.py --derive

Exactly one of a tag and `--derive` is required, so a dropped argument is an
error rather than a check that passes.

Exit status: 0 when they match (or `--derive` read a version), 1 when they
differ, 2 when `Cargo.toml` cannot be read or has no version.

It parses `Cargo.toml` with `tomllib` (Python 3.11+). On an older Python, such
as the 3.9 of the macOS command-line tools, it falls back to reading the
`version = "..."` line of the `[package]` table.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import sys

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11
    tomllib = None  # type: ignore[assignment]

DEFAULT_MANIFEST = pathlib.Path(__file__).resolve().parent.parent / "Cargo.toml"


class ManifestError(Exception):
    """`Cargo.toml` is missing, unparsable or has no `[package].version`."""


TABLE = re.compile(r"^\s*\[")
VERSION = re.compile(r"""^\s*version\s*=\s*"([^"]*)"\s*(?:#.*)?$""")


def package_version_by_line(text: str) -> str | None:
    """`[package].version` read line by line: the fallback when `tomllib` is missing."""
    in_package = False
    for line in text.splitlines():
        if TABLE.match(line):
            in_package = line.strip() == "[package]"
        elif in_package:
            match = VERSION.match(line)
            if match:
                return match.group(1)
    return None


def crate_version(manifest: pathlib.Path) -> str:
    """`[package].version` of the manifest at `manifest`."""
    try:
        if tomllib is None:
            version = package_version_by_line(manifest.read_text(encoding="utf-8"))
        else:
            with manifest.open("rb") as file:
                version = tomllib.load(file).get("package", {}).get("version")
    except (OSError, UnicodeDecodeError, ValueError) as error:
        # `tomllib.TOMLDecodeError` is a `ValueError`.
        raise ManifestError(f"cannot read {manifest}: {error}") from None
    if not isinstance(version, str) or not version:
        raise ManifestError(f"{manifest} has no [package].version string")
    return version


def expected_tag(version: str) -> str:
    """The tag a release of `version` must carry."""
    return f"v{version}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    which = parser.add_mutually_exclusive_group(required=True)
    which.add_argument("tag", nargs="?", help="the pushed tag, e.g. v0.1.0 (GITHUB_REF_NAME)")
    which.add_argument(
        "--derive",
        action="store_true",
        help="print the tag the Cargo.toml version calls for instead of checking one",
    )
    parser.add_argument(
        "--manifest",
        type=pathlib.Path,
        default=DEFAULT_MANIFEST,
        help="path to Cargo.toml (default: the repository's)",
    )
    args = parser.parse_args(argv)

    try:
        version = crate_version(args.manifest)
    except ManifestError as error:
        print(f"::error::{error}")
        return 2

    want = expected_tag(version)
    if args.derive:
        print(f"Cargo.toml version {version}; a release of it is tagged {want}")
        return 0
    if args.tag != want:
        print(
            f"::error::tag {args.tag!r} does not match Cargo.toml version {version!r}; "
            f"expected {want!r}"
        )
        return 1
    print(f"tag {args.tag} matches Cargo.toml version {version}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
