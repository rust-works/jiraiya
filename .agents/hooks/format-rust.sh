#!/usr/bin/env bash
# Antigravity PostToolUse adapter for .claude/hooks/format-rust.sh.
# Always emits {} on stdout and exits 0 so hook errors fail open.

set -u

finish() {
  printf '{}\n'
  exit 0
}

command -v jq >/dev/null 2>&1 || finish

input="$(cat)"
[ -n "$input" ] || finish
jq empty <<<"$input" >/dev/null 2>&1 || finish

# Skip formatting if the tool call itself failed.
err="$(jq -r '.error // empty' <<<"$input")"
[ -z "$err" ] || finish

# Extract file path from Antigravity CLI (Path) or IDE (TargetFile) payloads.
file_path="$(jq -r '
  .toolCall.args.Path
  // .toolCall.args.TargetFile
  // .toolCall.args.targetFile
  // .toolCall.args.path
  // .toolCall.args.file_path
  // .tool_input.file_path
  // empty
' <<<"$input")"

[ -n "$file_path" ] || finish
case "$file_path" in
  *.rs) ;;
  *) finish ;;
esac

script_dir="$(cd "$(dirname "$0")" && pwd)"
script_repo="$(cd "$script_dir/../.." && pwd)"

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

# Resolve relative paths against cwd first (Antigravity's agent CWD), then project_dir.
case "$file_path" in
  /*) ;;
  *)
    if [ -n "$cwd" ] && [ -f "$cwd/$file_path" ]; then
      file_path="$cwd/$file_path"
    elif [ -f "$project_dir/$file_path" ]; then
      file_path="$project_dir/$file_path"
    fi
    ;;
esac

[ -f "$file_path" ] || finish

target_hook="$project_dir/.claude/hooks/format-rust.sh"
if [ ! -x "$target_hook" ]; then
  target_hook="$script_repo/.claude/hooks/format-rust.sh"
fi
[ -x "$target_hook" ] || finish

claude_input="$(jq -n --arg path "$file_path" '{tool_input: {file_path: $path}}')"
CLAUDE_PROJECT_DIR="$project_dir" "$target_hook" <<<"$claude_input" >/dev/null 2>&1 || true

finish
