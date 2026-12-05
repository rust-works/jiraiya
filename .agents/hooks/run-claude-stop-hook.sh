#!/usr/bin/env bash
# Antigravity Stop hook adapter for Claude Code Stop hooks (.claude/hooks/*.sh).
# Translates Antigravity's Stop JSON payload (continuationActive, terminationReason,
# cwd/workspacePaths) into Claude Code's stop_hook_active payload, runs the target
# Claude hook script, and translates exit code 2 + stderr into Antigravity's
# `{"decision": "continue", "reason": "..."}` JSON output on stdout.

set -u

allow() {
  printf '{"decision":"allow"}\n'
  exit 0
}

if [ "$#" -lt 1 ] || [ -z "$1" ]; then
  echo "Antigravity Stop hook adapter: missing target hook script path" >&2
  allow
fi

hook_script="$1"
case "$hook_script" in
  /*) ;;
  *)
    if [ -e "$PWD/$hook_script" ]; then
      hook_script="$PWD/$hook_script"
    else
      script_dir="$(cd "$(dirname "$0")" && pwd)" || allow
      hook_script="$script_dir/../$hook_script"
    fi
    ;;
esac

input="$(cat)"
command -v jq >/dev/null 2>&1 || {
  echo "Antigravity Stop hook adapter: jq is unavailable" >&2
  allow
}

if [ ! -x "$hook_script" ]; then
  echo "Antigravity Stop hook adapter: hook script is not executable: $hook_script" >&2
  allow
fi

# Only gate normal turn completions. If the turn ended due to cancel, error,
# invocation/token limits, or another hook termination, allow stopping.
termination_reason="$(jq -r '.terminationReason // empty' <<<"$input" 2>/dev/null)" || allow
if [ -n "$termination_reason" ] && [ "$termination_reason" != "NO_TOOL_CALL" ]; then
  allow
fi

# Re-entrancy guard: Antigravity sets continuationActive=true while the agent is
# doing work requested by an earlier Stop hook in the same turn. Map both fields
# to Claude Code's stop_hook_active so the underlying hook can also guard itself.
active="$(jq -r '
  if (.continuationActive // false) == true or (.stop_hook_active // false) == true then
    "true"
  else
    "false"
  end
' <<<"$input" 2>/dev/null)" || allow

if [ "$active" = "true" ]; then
  allow
fi

# Resolve the git worktree root for CLAUDE_PROJECT_DIR. Antigravity runs hook
# commands with CWD set to `.agents/`, whereas Claude Code hooks expect
# CLAUDE_PROJECT_DIR to be the repository/worktree root.
candidate="$(jq -r '.cwd // .workspacePaths[0] // empty' <<<"$input" 2>/dev/null)"
if [ -z "$candidate" ] || [ ! -d "$candidate" ]; then
  script_dir="$(cd "$(dirname "$0")" && pwd)" || allow
  candidate="$(cd "$script_dir/../.." && pwd)" || allow
fi

project_dir="$(git -C "$candidate" rev-parse --show-toplevel 2>/dev/null)"
if [ -z "$project_dir" ] || [ ! -d "$project_dir" ]; then
  project_dir="$candidate"
fi

claude_input="$(jq -nc --argjson active "$active" '{"stop_hook_active": $active}' 2>/dev/null)" || allow

reason="$(CLAUDE_PROJECT_DIR="$project_dir" "$hook_script" <<<"$claude_input" 2>&1 >/dev/null)"
status=$?

if [ "$status" -eq 2 ] && [ -n "$reason" ]; then
  jq -nc --arg reason "$reason" '{"decision": "continue", "reason": $reason}' || allow
  exit 0
fi

# Non-blocking (exit 0) or unexpected failure: forward diagnostics to stderr and allow stop.
if [ -n "$reason" ]; then
  printf '%s\n' "$reason" >&2
fi
allow
