#!/usr/bin/env python3
"""Tests for Antigravity .agents/ skills, hooks config, and hook adapters."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
AGENTS_DIR = ROOT / '.agents'
SKILLS_JSON = AGENTS_DIR / 'skills.json'
HOOKS_JSON = AGENTS_DIR / 'hooks.json'
FORMAT_ADAPTER = AGENTS_DIR / 'hooks/format-rust.sh'
STOP_ADAPTER = AGENTS_DIR / 'hooks/run-claude-stop-hook.sh'
CLAUDE_FORMAT_HOOK = ROOT / '.claude/hooks/format-rust.sh'
CLAUDE_SNAPSHOT_HOOK = ROOT / '.claude/hooks/check-snapshots.sh'
CLAUDE_COMMIT_HOOK = ROOT / '.claude/hooks/check-commit-messages.sh'

EXPECTED_SKILLS = {
    'changelog',
    'commit-twiddle',
    'format-table',
    'release',
    'update-adr-inventory',
    'update-snapshots',
    'version-bump',
}


def parse_frontmatter(text: str) -> dict[str, str]:
    """Extract simple YAML frontmatter key/value pairs from SKILL.md."""
    match = re.match(r'^---\n(.*?)\n---\n', text, re.DOTALL)
    if not match:
        return {}
    fields: dict[str, str] = {}
    for line in match.group(1).splitlines():
        if ':' in line and not line.startswith((' ', '\t')):
            key, val = line.split(':', 1)
            fields[key.strip()] = val.strip()
    return fields


class AntigravityConfigTests(unittest.TestCase):
    def test_skills_json_registers_all_claude_skills(self):
        data = json.loads(SKILLS_JSON.read_text(encoding='utf-8'))
        entries = data.get('entries')
        self.assertIsInstance(entries, list)
        paths = [entry.get('path') for entry in entries if isinstance(entry, dict)]
        self.assertIn('.claude/skills', paths)

        skills_dir = ROOT / '.claude/skills'
        found_skills = {
            p.name for p in skills_dir.iterdir() if p.is_dir() and (p / 'SKILL.md').is_file()
        }
        self.assertEqual(found_skills, EXPECTED_SKILLS)

        for skill in sorted(found_skills):
            with self.subTest(skill=skill):
                fm = parse_frontmatter((skills_dir / skill / 'SKILL.md').read_text(encoding='utf-8'))
                self.assertEqual(fm.get('name'), skill)
                self.assertTrue(fm.get('description'), f'{skill} missing description')

    def test_hooks_json_schema_and_executable_targets(self):
        data = json.loads(HOOKS_JSON.read_text(encoding='utf-8'))
        self.assertEqual(
            set(data.keys()),
            {'format-rust', 'check-snapshots', 'check-commit-messages'},
        )

        # PostToolUse uses grouped {matcher, hooks} wrappers.
        post_groups = data['format-rust'].get('PostToolUse')
        self.assertIsInstance(post_groups, list)
        self.assertEqual(len(post_groups), 1)
        matcher = re.compile(post_groups[0]['matcher'])
        for tool_name in (
            'edit_file',
            'write_file',
            'replace_file_content',
            'multi_replace_file_content',
            'write_to_file',
        ):
            self.assertTrue(matcher.fullmatch(tool_name), f'matcher missed {tool_name}')
        self.assertFalse(matcher.fullmatch('read_file'))
        self.assertFalse(matcher.fullmatch('run_command'))

        post_handlers = post_groups[0].get('hooks')
        self.assertIsInstance(post_handlers, list)
        self.assertEqual(len(post_handlers), 1)
        self.assertEqual(post_handlers[0].get('type'), 'command')
        cmd_path = (AGENTS_DIR / post_handlers[0]['command']).resolve()
        self.assertEqual(cmd_path, FORMAT_ADAPTER.resolve())
        self.assertTrue(os.access(cmd_path, os.X_OK))

        # Stop uses flat handler lists directly.
        for hook_name, expected_claude_hook in (
            ('check-snapshots', CLAUDE_SNAPSHOT_HOOK),
            ('check-commit-messages', CLAUDE_COMMIT_HOOK),
        ):
            with self.subTest(hook=hook_name):
                handlers = data[hook_name].get('Stop')
                self.assertIsInstance(handlers, list)
                self.assertEqual(len(handlers), 1)
                self.assertEqual(handlers[0].get('type'), 'command')
                parts = handlers[0]['command'].split()
                self.assertEqual(len(parts), 2)
                adapter_path = (AGENTS_DIR / parts[0]).resolve()
                target_path = (AGENTS_DIR / parts[1]).resolve()
                self.assertEqual(adapter_path, STOP_ADAPTER.resolve())
                self.assertEqual(target_path, expected_claude_hook.resolve())
                self.assertTrue(os.access(adapter_path, os.X_OK))
                self.assertTrue(os.access(target_path, os.X_OK))


class HookTestBase(unittest.TestCase):
    TOOLS = (
        'basename',
        'bash',
        'cat',
        'cut',
        'dirname',
        'git',
        'grep',
        'head',
        'jq',
        'mkdir',
        'mktemp',
        'mv',
        'rm',
        'rustfmt',
        'sed',
    )

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='agy-hooks-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        for tool in self.TOOLS:
            resolved = shutil.which(tool)
            if resolved:
                (self.bin / tool).symlink_to(resolved)

        self.repo = self.root / 'repo with spaces'
        self.repo.mkdir()
        self.git_env = dict(
            os.environ,
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_NOSYSTEM='1',
            GIT_AUTHOR_NAME='Hook Test',
            GIT_AUTHOR_EMAIL='hook-test@example.com',
            GIT_COMMITTER_NAME='Hook Test',
            GIT_COMMITTER_EMAIL='hook-test@example.com',
        )
        self.git('init', '-q', '-b', 'main')
        (self.repo / '.claude/hooks').mkdir(parents=True)
        (self.repo / '.agents/hooks').mkdir(parents=True)
        for src, dst in (
            (CLAUDE_FORMAT_HOOK, self.repo / '.claude/hooks/format-rust.sh'),
            (CLAUDE_SNAPSHOT_HOOK, self.repo / '.claude/hooks/check-snapshots.sh'),
            (CLAUDE_COMMIT_HOOK, self.repo / '.claude/hooks/check-commit-messages.sh'),
            (FORMAT_ADAPTER, self.repo / '.agents/hooks/format-rust.sh'),
            (STOP_ADAPTER, self.repo / '.agents/hooks/run-claude-stop-hook.sh'),
        ):
            shutil.copy2(src, dst)
            dst.chmod(0o755)
        (self.repo / 'README.md').write_text('fixture\n', encoding='utf-8')
        self.git('add', '.')
        self.git('commit', '-q', '-m', 'chore(repo): initial fixture')

        self.env = dict(
            self.git_env,
            PATH=str(self.bin),
            AI_SCRATCH=str(self.root / 'scratch with spaces'),
        )
        self.env.pop('CLAUDE_PROJECT_DIR', None)
        self.env.pop('ANTHROPIC_API_KEY', None)

    def git(self, *args, repo=None, input=None):
        target = repo or self.repo
        return subprocess.run(
            ['git', '-C', str(target), *args],
            input=input,
            env=self.git_env,
            text=True,
            capture_output=True,
            check=True,
        ).stdout.strip()


class FormatRustAdapterTests(HookTestBase):
    def run_format(self, payload, cwd=None, repo=None):
        target_repo = repo or self.repo
        adapter = target_repo / '.agents/hooks/format-rust.sh'
        run_cwd = cwd if cwd is not None else target_repo / '.agents'
        stdin_text = payload if isinstance(payload, str) else json.dumps(payload)
        return subprocess.run(
            [str(self.bin / 'bash'), str(adapter)],
            env=self.env,
            cwd=run_cwd,
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=10,
        )

    def test_formats_rust_across_cli_ide_and_fallback_payloads(self):
        unformatted = 'fn   main( ){\nprintln!("hi");}\n'
        formatted = 'fn main() {\n    println!("hi");\n}\n'
        cases = [
            ('Path', lambda p: {'toolCall': {'name': 'edit_file', 'args': {'Path': p}}}),
            (
                'TargetFile',
                lambda p: {'toolCall': {'name': 'replace_file_content', 'args': {'TargetFile': p}}},
            ),
            ('targetFile', lambda p: {'toolCall': {'name': 'write_to_file', 'args': {'targetFile': p}}}),
            ('path', lambda p: {'toolCall': {'name': 'write_file', 'args': {'path': p}}}),
            ('file_path', lambda p: {'toolCall': {'name': 'write_file', 'args': {'file_path': p}}}),
        ]
        for idx, (label, make_payload) in enumerate(cases):
            with self.subTest(field=label):
                rs_file = self.repo / f'src_{idx}.rs'
                rs_file.write_text(unformatted, encoding='utf-8')
                payload = make_payload(str(rs_file))
                payload['cwd'] = str(self.repo)
                payload['workspacePaths'] = [str(self.repo)]
                res = self.run_format(payload)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(res.stdout.strip(), '{}')
                self.assertEqual(rs_file.read_text(encoding='utf-8'), formatted)

    def test_resolves_relative_paths_against_cwd_and_worktree_subdir(self):
        subdir = self.repo / 'src/nested'
        subdir.mkdir(parents=True)
        rs_a = subdir / 'a.rs'
        rs_b = self.repo / 'b.rs'
        unformatted = 'fn   f( ){}\n'
        rs_a.write_text(unformatted, encoding='utf-8')
        rs_b.write_text(unformatted, encoding='utf-8')

        # Relative to cwd (subdir)
        res_a = self.run_format(
            {'cwd': str(subdir), 'toolCall': {'name': 'edit_file', 'args': {'Path': 'a.rs'}}}
        )
        self.assertEqual(res_a.returncode, 0)
        self.assertEqual(res_a.stdout.strip(), '{}')
        self.assertEqual(rs_a.read_text(encoding='utf-8'), 'fn f() {}\n')

        # Relative to repo root while cwd is subdir
        res_b = self.run_format(
            {'cwd': str(subdir), 'toolCall': {'name': 'edit_file', 'args': {'Path': 'b.rs'}}}
        )
        self.assertEqual(res_b.returncode, 0)
        self.assertEqual(res_b.stdout.strip(), '{}')
        self.assertEqual(rs_b.read_text(encoding='utf-8'), 'fn f() {}\n')

    def test_skips_non_rust_and_failed_tool_calls(self):
        md_file = self.repo / 'notes.md'
        md_file.write_text('#   unformatted   markdown\n', encoding='utf-8')
        res_md = self.run_format(
            {'cwd': str(self.repo), 'toolCall': {'name': 'edit_file', 'args': {'Path': str(md_file)}}}
        )
        self.assertEqual(res_md.returncode, 0)
        self.assertEqual(res_md.stdout.strip(), '{}')
        self.assertEqual(md_file.read_text(encoding='utf-8'), '#   unformatted   markdown\n')

        rs_file = self.repo / 'err.rs'
        unformatted = 'fn   err( ){}\n'
        rs_file.write_text(unformatted, encoding='utf-8')
        res_err = self.run_format(
            {
                'cwd': str(self.repo),
                'error': 'exit status 1',
                'toolCall': {'name': 'edit_file', 'args': {'Path': str(rs_file)}},
            }
        )
        self.assertEqual(res_err.returncode, 0)
        self.assertEqual(res_err.stdout.strip(), '{}')
        self.assertEqual(rs_file.read_text(encoding='utf-8'), unformatted)

    def test_fails_open_on_missing_jq_or_invalid_json(self):
        res_bad = self.run_format('not-json')
        self.assertEqual(res_bad.returncode, 0)
        self.assertEqual(res_bad.stdout.strip(), '{}')

        (self.bin / 'jq').unlink()
        rs_file = self.repo / 'no_jq.rs'
        rs_file.write_text('fn   x( ){}\n', encoding='utf-8')
        res_no_jq = self.run_format(
            {'cwd': str(self.repo), 'toolCall': {'name': 'edit_file', 'args': {'Path': str(rs_file)}}}
        )
        self.assertEqual(res_no_jq.returncode, 0)
        self.assertEqual(res_no_jq.stdout.strip(), '{}')
        self.assertEqual(rs_file.read_text(encoding='utf-8'), 'fn   x( ){}\n')

    def test_works_in_git_worktree(self):
        wt = self.root / 'worktree-one'
        self.git('worktree', 'add', '-q', '-b', 'wt-branch', str(wt))
        sub = wt / 'sub'
        sub.mkdir()
        rs_file = sub / 'wt.rs'
        rs_file.write_text('fn   wt( ){}\n', encoding='utf-8')
        res = self.run_format(
            {
                'cwd': str(sub),
                'workspacePaths': [str(wt)],
                'toolCall': {'name': 'write_file', 'args': {'Path': str(rs_file)}},
            },
            repo=wt,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.strip(), '{}')
        self.assertEqual(rs_file.read_text(encoding='utf-8'), 'fn wt() {}\n')


class StopAdapterTests(HookTestBase):
    def setUp(self):
        super().setUp()
        self.calls = self.root / 'stop-calls'
        self.mock_hook = self.root / 'mock-stop-hook.sh'
        self.mock_hook.write_text(
            '''#!/usr/bin/env bash
cat > "$HOOK_STDIN_LOG"
printf '%s\\n' "$CLAUDE_PROJECT_DIR" >> "$HOOK_CALLS"
case "$MOCK_MODE" in
  allow) exit 0 ;;
  allow-note) echo "skip note" >&2; exit 0 ;;
  block) printf 'line 1\\nline 2\\n' >&2; exit 2 ;;
  block-empty) exit 2 ;;
  unexpected) echo "boom" >&2; exit 124 ;;
esac
''',
            encoding='utf-8',
        )
        self.mock_hook.chmod(0o755)
        self.stdin_log = self.root / 'hook-stdin.json'
        self.env['HOOK_CALLS'] = str(self.calls)
        self.env['HOOK_STDIN_LOG'] = str(self.stdin_log)
        self.env['MOCK_MODE'] = 'allow'

    def run_stop(self, target, payload, cwd=None, repo=None):
        target_repo = repo or self.repo
        adapter = target_repo / '.agents/hooks/run-claude-stop-hook.sh'
        run_cwd = cwd if cwd is not None else target_repo / '.agents'
        stdin_text = payload if isinstance(payload, str) else json.dumps(payload)
        return subprocess.run(
            [str(self.bin / 'bash'), str(adapter), target],
            env=self.env,
            cwd=run_cwd,
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=10,
        )

    def test_translates_exit_codes_and_captures_stdin(self):
        self.env['MOCK_MODE'] = 'block'
        res = self.run_stop(
            str(self.mock_hook),
            {'cwd': str(self.repo), 'terminationReason': 'NO_TOOL_CALL', 'continuationActive': False},
        )
        self.assertEqual(res.returncode, 0)
        out = json.loads(res.stdout)
        self.assertEqual(out['decision'], 'continue')
        self.assertEqual(out['reason'], 'line 1\nline 2')
        self.assertEqual(json.loads(self.stdin_log.read_text()), {'stop_hook_active': False})

        self.env['MOCK_MODE'] = 'allow'
        res_allow = self.run_stop(str(self.mock_hook), {'cwd': str(self.repo)})
        self.assertEqual(res_allow.returncode, 0)
        self.assertEqual(json.loads(res_allow.stdout), {'decision': 'allow'})

        self.env['MOCK_MODE'] = 'allow-note'
        res_note = self.run_stop(str(self.mock_hook), {'cwd': str(self.repo)})
        self.assertEqual(res_note.returncode, 0)
        self.assertEqual(json.loads(res_note.stdout), {'decision': 'allow'})
        self.assertIn('skip note', res_note.stderr)

    def test_reentrancy_and_termination_reason_guards(self):
        self.env['MOCK_MODE'] = 'block'
        for payload in (
            {'cwd': str(self.repo), 'continuationActive': True, 'terminationReason': 'NO_TOOL_CALL'},
            {'cwd': str(self.repo), 'stop_hook_active': True},
            {'cwd': str(self.repo), 'terminationReason': 'USER_CANCELED'},
            {'cwd': str(self.repo), 'terminationReason': 'ERROR'},
            {'cwd': str(self.repo), 'terminationReason': 'MAX_INVOCATIONS'},
        ):
            with self.subTest(payload=payload):
                res = self.run_stop(str(self.mock_hook), payload)
                self.assertEqual(res.returncode, 0)
                self.assertEqual(json.loads(res.stdout), {'decision': 'allow'})
        self.assertFalse(self.calls.exists())

    def test_fail_open_on_unexpected_exit_missing_jq_or_missing_target(self):
        self.env['MOCK_MODE'] = 'unexpected'
        res_unexp = self.run_stop(str(self.mock_hook), {'cwd': str(self.repo)})
        self.assertEqual(res_unexp.returncode, 0)
        self.assertEqual(json.loads(res_unexp.stdout), {'decision': 'allow'})
        self.assertIn('boom', res_unexp.stderr)

        self.env['MOCK_MODE'] = 'block-empty'
        res_empty = self.run_stop(str(self.mock_hook), {'cwd': str(self.repo)})
        self.assertEqual(res_empty.returncode, 0)
        self.assertEqual(json.loads(res_empty.stdout), {'decision': 'allow'})

        res_missing = self.run_stop('../.claude/hooks/does-not-exist.sh', {'cwd': str(self.repo)})
        self.assertEqual(res_missing.returncode, 0)
        self.assertEqual(json.loads(res_missing.stdout), {'decision': 'allow'})
        self.assertIn('missing or not executable', res_missing.stderr)

        res_bad_json = self.run_stop(str(self.mock_hook), 'not-json')
        self.assertEqual(res_bad_json.returncode, 0)
        self.assertEqual(json.loads(res_bad_json.stdout), {'decision': 'allow'})

        (self.bin / 'jq').unlink()
        res_no_jq = self.run_stop(str(self.mock_hook), {'cwd': str(self.repo)})
        self.assertEqual(res_no_jq.returncode, 0)
        self.assertEqual(json.loads(res_no_jq.stdout), {'decision': 'allow'})
        self.assertIn('jq is unavailable', res_no_jq.stderr)

    def test_e2e_check_snapshots_main_and_worktree(self):
        # Clean repo allows stop.
        res_clean = self.run_stop(
            '../.claude/hooks/check-snapshots.sh',
            {'cwd': str(self.repo), 'terminationReason': 'NO_TOOL_CALL'},
        )
        self.assertEqual(res_clean.returncode, 0)
        self.assertEqual(json.loads(res_clean.stdout), {'decision': 'allow'})

        # Add a tracked src/cli file and tests/snapshots file in main, then edit CLI surface.
        (self.repo / 'src/cli').mkdir(parents=True)
        (self.repo / 'tests/snapshots').mkdir(parents=True)
        (self.repo / 'src/cli/cmd.rs').write_text('pub fn run() {}\n', encoding='utf-8')
        (self.repo / 'tests/snapshots/help.snap').write_text('help\n', encoding='utf-8')
        self.git('add', '.')
        self.git('commit', '-q', '-m', 'feat(cli): add cli cmd')

        # Create a separate git worktree to verify independent detection.
        wt = self.root / 'worktree-snap'
        self.git('worktree', 'add', '-q', '-b', 'wt-snap', str(wt))

        # Edit src/cli/cmd.rs ONLY in the worktree (main stays clean).
        (wt / 'src/cli/cmd.rs').write_text('pub fn run() { /* changed */ }\n', encoding='utf-8')

        # Main checkout still allows stop.
        res_main = self.run_stop(
            '../.claude/hooks/check-snapshots.sh',
            {'cwd': str(self.repo), 'terminationReason': 'NO_TOOL_CALL'},
        )
        self.assertEqual(json.loads(res_main.stdout), {'decision': 'allow'})

        # Worktree (even from a subdirectory cwd) blocks with continue + update-snapshots reason.
        res_wt = self.run_stop(
            '../.claude/hooks/check-snapshots.sh',
            {'cwd': str(wt / 'src/cli'), 'terminationReason': 'NO_TOOL_CALL'},
            repo=wt,
        )
        self.assertEqual(res_wt.returncode, 0)
        out_wt = json.loads(res_wt.stdout)
        self.assertEqual(out_wt['decision'], 'continue')
        self.assertIn('update-snapshots', out_wt['reason'])
        self.assertIn('src/cli/cmd.rs', out_wt['reason'])

        # Updating snapshot in worktree allows stop again.
        (wt / 'tests/snapshots/help.snap').write_text('help v2\n', encoding='utf-8')
        res_wt_fixed = self.run_stop(
            '../.claude/hooks/check-snapshots.sh',
            {'cwd': str(wt), 'terminationReason': 'NO_TOOL_CALL'},
            repo=wt,
        )
        self.assertEqual(json.loads(res_wt_fixed.stdout), {'decision': 'allow'})

    def test_e2e_check_commit_messages_main_and_worktree(self):
        omni_calls = self.root / 'omni-calls'
        omni_stub = self.bin / 'omni-dev'
        omni_stub.write_text(
            '''#!/usr/bin/env bash
pwd >> "$OMNI_CALLS"
case "$OMNI_MODE" in
  clean) echo '{"commits":[],"summary":{"error_count":0,"warning_count":0}}'; exit 0 ;;
  error) echo '{"commits":[{"issues":[{"severity":"error","rule":"invalid scope"}]}],"summary":{"error_count":1,"warning_count":0}}'; exit 1 ;;
esac
''',
            encoding='utf-8',
        )
        omni_stub.chmod(0o755)
        self.env['OMNI_CALLS'] = str(omni_calls)

        wt = self.root / 'worktree-commit'
        self.git('worktree', 'add', '-q', '-b', 'wt-commit', str(wt))

        # Worktree blocked on invalid commit finding.
        self.env['OMNI_MODE'] = 'error'
        res_block = self.run_stop(
            '../.claude/hooks/check-commit-messages.sh',
            {'cwd': str(wt), 'terminationReason': 'NO_TOOL_CALL'},
            repo=wt,
        )
        self.assertEqual(res_block.returncode, 0)
        out_block = json.loads(res_block.stdout)
        self.assertEqual(out_block['decision'], 'continue')
        self.assertIn('commit-twiddle', out_block['reason'])

        # Clean run caches per-worktree git_dir independently from main.
        self.env['OMNI_MODE'] = 'clean'
        res_wt_ok = self.run_stop(
            '../.claude/hooks/check-commit-messages.sh',
            {'cwd': str(wt), 'terminationReason': 'NO_TOOL_CALL'},
            repo=wt,
        )
        self.assertEqual(json.loads(res_wt_ok.stdout), {'decision': 'allow'})

        res_main_ok = self.run_stop(
            '../.claude/hooks/check-commit-messages.sh',
            {'cwd': str(self.repo), 'terminationReason': 'NO_TOOL_CALL'},
        )
        self.assertEqual(json.loads(res_main_ok.stdout), {'decision': 'allow'})

        called_cwds = [Path(line).resolve() for line in omni_calls.read_text().splitlines()]
        self.assertEqual(called_cwds, [wt.resolve(), wt.resolve(), self.repo.resolve()])


if __name__ == '__main__':
    unittest.main(verbosity=2)
