#!/usr/bin/env python3
"""Fail unless a release tag names the version in `Cargo.toml`.

The release workflow runs on any pushed `v*` tag. A tag that does not match
the crate's version would build archives labelled with one version and publish
the crate under another, so the workflow runs this before it builds anything:

    python3 scripts/check_release_tag.py v0.1.0

The tag must be exactly `v` followed by `[package].version`; a pre-release or
build suffix is compared as written, not normalised.

Exit status: 0 when they match, 1 when they differ, 2 when `Cargo.toml` cannot
be read or has no version.
"""

from __future__ import annotations

import argparse
import pathlib
import sys
import tomllib

DEFAULT_MANIFEST = pathlib.Path(__file__).resolve().parent.parent / "Cargo.toml"


class ManifestError(Exception):
    """`Cargo.toml` is missing, unparsable or has no `[package].version`."""


def crate_version(manifest: pathlib.Path) -> str:
    """`[package].version` of the manifest at `manifest`."""
    try:
        with manifest.open("rb") as file:
            data = tomllib.load(file)
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise ManifestError(f"cannot read {manifest}: {error}") from None
    version = data.get("package", {}).get("version")
    if not isinstance(version, str) or not version:
        raise ManifestError(f"{manifest} has no [package].version string")
    return version


def expected_tag(version: str) -> str:
    """The tag a release of `version` must carry."""
    return f"v{version}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tag", help="the pushed tag, e.g. v0.1.0 (GITHUB_REF_NAME)")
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
