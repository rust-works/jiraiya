#!/bin/bash

# Build script that runs cargo build, fmt check, clippy, tests and docs.
# Exits on first failure. Mirrors what CI checks so snapshot drift
# (e.g. tests/snapshots/integration_test__help_all_output.snap) is
# caught locally rather than only in CI. See
# .claude/skills/update-snapshots/SKILL.md for handling drift.

set -e

echo "🔨 Building project..."
cargo build

echo "✅ Build successful!"

echo "🎨 Checking code formatting..."
cargo fmt --check

echo "✅ Code formatting check passed!"

echo "🔍 Running clippy checks..."
cargo clippy --all-targets --all-features -- -D warnings
# Default features too, as CI does: without `mcp`, code that only the MCP
# server uses is dead, which the all-features run cannot see.
cargo clippy --all-targets -- -D warnings

echo "✅ Clippy checks passed!"

echo "🧪 Running tests..."
cargo test --all-features

echo "✅ Tests passed!"

echo "📚 Building documentation..."
RUSTDOCFLAGS="${RUSTDOCFLAGS:+$RUSTDOCFLAGS }-D warnings" cargo doc --no-deps --document-private-items --all-features

echo "✅ All checks passed! 🎉"
