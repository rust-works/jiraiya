#!/usr/bin/env bash
# Antigravity PostToolUse hook adapter for .claude/hooks/format-rust.sh.
# Translates Antigravity's toolCall JSON payload into Claude Code's tool_input
# format, delegates to .claude/hooks/format-rust.sh, and emits `{}` on stdout.
# Non-blocking: always emits `{}` and exits 0.

set -u

finish() {
  printf '{}\n'
  exit 0
}

input="$(cat)"
command -v jq >/dev/null 2>&1 || finish

# Skip formatting when the edit/write tool itself failed.
if [ -n "$(jq -r '.error // empty' <<<"$input" 2>/dev/null)" ]; then
  finish
fi

file_path="$(jq -r '
  .toolCall.args.Path //
  .toolCall.args.TargetFile //
  .toolCall.args.targetFile //
  .toolCall.args.path //
  .toolCall.args.file_path //
  .tool_input.file_path //
  empty
' <<<"$input" 2>/dev/null)"

case "$file_path" in
  *.rs) ;;
  *) finish ;;
esac

script_dir="$(cd "$(dirname "$0")" && pwd)" || finish
repo_root="$(cd "$script_dir/../.." && pwd)" || finish
claude_hook="$repo_root/.claude/hooks/format-rust.sh"
[ -x "$claude_hook" ] || finish

work_dir="$(jq -r '.cwd // .workspacePaths[0] // empty' <<<"$input" 2>/dev/null)"
if [ -z "$work_dir" ] || [ ! -d "$work_dir" ]; then
  work_dir="$repo_root"
fi

# If file_path is relative and not under work_dir (for example when cwd is a
# subdirectory while TargetFile is repo-relative), fall back to the git root
# or repo_root if the file exists there.
case "$file_path" in
  /*) ;;
  *)
    if [ ! -f "$work_dir/$file_path" ]; then
      git_root="$(git -C "$work_dir" rev-parse --show-toplevel 2>/dev/null || true)"
      if [ -n "$git_root" ] && [ -f "$git_root/$file_path" ]; then
        work_dir="$git_root"
      elif [ -f "$repo_root/$file_path" ]; then
        work_dir="$repo_root"
      fi
    fi
    ;;
esac

claude_input="$(jq -nc --arg path "$file_path" '{"tool_input": {"file_path": $path}}' 2>/dev/null)" || finish
CLAUDE_PROJECT_DIR="$work_dir" "$claude_hook" <<<"$claude_input" >/dev/null 2>&1 || true

finish
