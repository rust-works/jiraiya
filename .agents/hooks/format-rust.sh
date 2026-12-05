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
[ -n "$input" ] || finish
command -v jq >/dev/null 2>&1 || finish

# Skip formatting when the edit/write tool itself failed.
err="$(jq -r '.error? | select(type == "string" and length > 0)' <<<"$input" 2>/dev/null)" || finish
if [ -n "$err" ]; then
  finish
fi

file_path="$(jq -r '
  [
    .toolCall?.args?.Path?,
    .toolCall?.args?.TargetFile?,
    .toolCall?.args?.targetFile?,
    .toolCall?.args?.path?,
    .toolCall?.args?.file_path?,
    .tool_input?.file_path?
  ] | map(select(type == "string" and length > 0)) | first // empty
' <<<"$input" 2>/dev/null)" || finish

case "$file_path" in
  *.rs) ;;
  *) finish ;;
esac

script_dir="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)" || finish
repo_root="$(CDPATH='' cd -- "$script_dir/../.." && pwd)" || finish
claude_hook="$repo_root/.claude/hooks/format-rust.sh"
[ -f "$claude_hook" ] && [ -x "$claude_hook" ] || finish

work_dir=""
while IFS= read -r dir; do
  if [ -n "$dir" ] && [ -d "$dir" ]; then
    work_dir="$dir"
    break
  fi
done < <(jq -r '
  [.cwd?, (.workspacePaths? | if type == "array" then .[0]? else empty end)]
  | .[] | select(type == "string" and length > 0)
' <<<"$input" 2>/dev/null)

if [ -z "$work_dir" ]; then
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
