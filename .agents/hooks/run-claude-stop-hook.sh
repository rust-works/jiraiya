#!/usr/bin/env bash
# Antigravity Stop adapter for Claude Code Stop hooks (.claude/hooks/*.sh).
# Translates Antigravity's camelCase stdin and JSON stdout contract to/from
# Claude Code's stop_hook_active stdin and exit-2 + stderr blocking contract.

set -u

allow() {
  printf '{"decision":"allow"}\n'
  exit 0
}

note() {
  echo "Antigravity Stop hook skipped: $*" >&2
}

target_arg="${1:-}"
[ -n "$target_arg" ] || { note "missing target hook path"; allow; }

command -v jq >/dev/null 2>&1 || { note "jq is unavailable"; allow; }

input="$(cat)"
if [ -z "$input" ]; then
  input='{}'
fi
jq empty <<<"$input" >/dev/null 2>&1 || { note "invalid JSON input"; allow; }

# Loop guard: do not re-trigger after a Stop hook already forced continuation.
# Note: Antigravity sets continuationActive=true for the rest of the turn once
# any Stop hook continues, matching Claude Code's global stop_hook_active flag.
if [ "$(jq -r '(.continuationActive // .stop_hook_active // false)' <<<"$input")" = "true" ]; then
  allow
fi

# Only run on normal turn completion (or when terminationReason is omitted).
termination_reason="$(jq -r '.terminationReason // empty' <<<"$input")"
if [ -n "$termination_reason" ] && [ "$termination_reason" != "NO_TOOL_CALL" ]; then
  allow
fi

script_dir="$(cd "$(dirname "$0")" && pwd)"
script_repo="$(cd "$script_dir/../.." && pwd)"
agents_dir="$(cd "$script_dir/.." && pwd)"

cwd="$(jq -r '.cwd // empty' <<<"$input")"
ws0="$(jq -r '.workspacePaths[0] // empty' <<<"$input")"

resolve_git_root() {
  local dir="$1"
  [ -n "$dir" ] && [ -d "$dir" ] || return 1
  git -C "$dir" rev-parse --show-toplevel 2>/dev/null || printf '%s\n' "$dir"
}

project_dir=""
if [ -n "$cwd" ] && [ -d "$cwd" ]; then
  project_dir="$(resolve_git_root "$cwd")"
elif [ -n "$ws0" ] && [ -d "$ws0" ]; then
  project_dir="$(resolve_git_root "$ws0")"
elif [ -n "${CLAUDE_PROJECT_DIR:-}" ] && [ -d "${CLAUDE_PROJECT_DIR:-}" ]; then
  project_dir="$(resolve_git_root "$CLAUDE_PROJECT_DIR")"
else
  project_dir="$script_repo"
fi

resolve_target() {
  local arg="$1" dir base
  case "$arg" in
    /*)
      [ -x "$arg" ] && { printf '%s\n' "$arg"; return 0; }
      ;;
    *)
      if [ -x "$project_dir/.agents/$arg" ]; then
        dir="$(cd "$(dirname "$project_dir/.agents/$arg")" && pwd)"
        base="$(basename "$project_dir/.agents/$arg")"
        printf '%s/%s\n' "$dir" "$base"
        return 0
      fi
      if [ -x "$arg" ]; then
        dir="$(cd "$(dirname "$arg")" && pwd)"
        base="$(basename "$arg")"
        printf '%s/%s\n' "$dir" "$base"
        return 0
      fi
      if [ -x "$agents_dir/$arg" ]; then
        dir="$(cd "$(dirname "$agents_dir/$arg")" && pwd)"
        base="$(basename "$agents_dir/$arg")"
        printf '%s/%s\n' "$dir" "$base"
        return 0
      fi
      ;;
  esac
  return 1
}

target_hook="$(resolve_target "$target_arg")" || {
  note "target hook is missing or not executable: $target_arg"
  allow
}

stderr_file="$(mktemp "${TMPDIR:-/tmp}/agy-stop-hook.XXXXXXXX")" || {
  note "cannot create temporary diagnostics file"
  allow
}
trap 'rm -f "$stderr_file"' EXIT

CLAUDE_PROJECT_DIR="$project_dir" "$target_hook" <<<'{"stop_hook_active":false}' >/dev/null 2>"$stderr_file"
status=$?

reason="$(cat "$stderr_file" 2>/dev/null || true)"
if [ "$status" -eq 2 ] && [ -n "$reason" ]; then
  jq -n --arg reason "$reason" '{decision: "continue", reason: $reason}'
  exit 0
fi

if [ -n "$reason" ]; then
  printf '%s\n' "$reason" >&2
fi

allow
