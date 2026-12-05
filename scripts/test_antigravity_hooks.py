#!/usr/bin/env python3
"""Exercise .agents/ skills and hooks configuration without AI requests."""

import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[1]
AGENTS_DIR = REPO_ROOT / '.agents'
SKILLS_JSON = AGENTS_DIR / 'skills.json'
HOOKS_JSON = AGENTS_DIR / 'hooks.json'
FORMAT_HOOK = AGENTS_DIR / 'hooks/format-rust.sh'
STOP_ADAPTER = AGENTS_DIR / 'hooks/run-claude-stop-hook.sh'


def make_git_env():
    """Return a clean git environment independent of machine config."""
    return dict(
        os.environ,
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_CONFIG_NOSYSTEM='1',
        GIT_AUTHOR_NAME='Hook Test',
        GIT_AUTHOR_EMAIL='hook-test@example.com',
        GIT_COMMITTER_NAME='Hook Test',
        GIT_COMMITTER_EMAIL='hook-test@example.com',
    )


def run_git(repo, env, *args, input=None):
    return subprocess.run(
        ['git', '-C', str(repo), *args],
        input=input,
        env=env,
        text=True,
        capture_output=True,
        check=True,
    ).stdout.strip()


def symlink_tools(bin_dir, tools):
    for tool in tools:
        path = shutil.which(tool)
        if path is None:
            raise AssertionError(f'required test dependency not found on PATH: {tool}')
        (bin_dir / tool).symlink_to(path)


class AntigravityConfigTests(unittest.TestCase):
    def test_skills_json_registers_all_claude_skills_with_frontmatter(self):
        config = json.loads(SKILLS_JSON.read_text())
        entries = config.get('entries')
        self.assertIsInstance(entries, list)
        self.assertEqual(entries, [{'path': '.claude/skills'}])

        skills_dir = REPO_ROOT / entries[0]['path']
        self.assertTrue(skills_dir.is_dir(), f'missing skills directory: {skills_dir}')
        found = {p.name for p in skills_dir.iterdir() if p.is_dir() and not p.name.startswith('.')}
        self.assertGreater(len(found), 0, 'expected at least one skill directory')

        for name in sorted(found):
            skill_md = skills_dir / name / 'SKILL.md'
            self.assertTrue(skill_md.is_file(), f'missing SKILL.md for {name}')
            text = skill_md.read_text()
            self.assertTrue(text.startswith('---\n'), f'{name}: missing YAML frontmatter')
            frontmatter = text.split('---', 2)[1]
            self.assertRegex(frontmatter, rf'(?m)^name:\s+{re.escape(name)}\s*$')
            self.assertRegex(frontmatter, r'(?m)^description:\s+\S+')

    def test_hooks_json_schema_and_executable_targets(self):
        config = json.loads(HOOKS_JSON.read_text())
        self.assertEqual(
            set(config.keys()),
            {'format-rust', 'check-snapshots', 'check-commit-messages'},
        )

        # PostToolUse is grouped with matcher + hooks.
        format_groups = config['format-rust']['PostToolUse']
        self.assertEqual(len(format_groups), 1)
        matcher = format_groups[0]['matcher']
        pattern = re.compile(f'^(?:{matcher})$')
        for tool in (
            'edit_file',
            'write_file',
            'replace_file_content',
            'multi_replace_file_content',
            'write_to_file',
        ):
            self.assertRegex(tool, pattern)
        for non_edit_tool in ('read_file', 'run_command', 'search_web', 'view_file'):
            self.assertNotRegex(non_edit_tool, pattern)

        format_handlers = format_groups[0]['hooks']
        self.assertEqual(len(format_handlers), 1)
        self.assertEqual(format_handlers[0]['type'], 'command')
        self.assertEqual(format_handlers[0]['timeout'], 60)

        # Stop hooks are flat arrays of handler objects directly.
        for hook_name, expected_timeout in (
            ('check-snapshots', 30),
            ('check-commit-messages', 120),
        ):
            handlers = config[hook_name]['Stop']
            self.assertIsInstance(handlers, list)
            self.assertEqual(len(handlers), 1)
            self.assertNotIn('matcher', handlers[0])
            self.assertNotIn('hooks', handlers[0])
            self.assertEqual(handlers[0]['type'], 'command')
            self.assertEqual(handlers[0]['timeout'], expected_timeout)

        # Every command (and target script argument) resolves from `.agents/`.
        all_commands = [
            format_handlers[0]['command'],
            config['check-snapshots']['Stop'][0]['command'],
            config['check-commit-messages']['Stop'][0]['command'],
        ]
        for command in all_commands:
            parts = shlex.split(command)
            for part in parts:
                resolved = (AGENTS_DIR / part).resolve()
                self.assertTrue(resolved.is_file(), f'missing script: {resolved}')
                self.assertTrue(os.access(resolved, os.X_OK), f'not executable: {resolved}')


class FormatRustAdapterTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='agy-fmt-hook-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / 'repo with spaces'
        self.repo.mkdir()
        self.git_env = make_git_env()
        run_git(self.repo, self.git_env, 'init', '-q', '-b', 'main')

        self.bin = self.root / 'bin'
        self.bin.mkdir()
        symlink_tools(self.bin, ('bash', 'cat', 'dirname', 'git', 'jq'))

        self.calls = self.root / 'rustfmt-calls'
        self.fake_rustfmt = self.bin / 'rustfmt'
        self.fake_rustfmt.write_text(
            '#!/bin/bash\n'
            'printf "%s|%s\\n" "$PWD" "$*" >> "$CALLS"\n'
        )
        self.fake_rustfmt.chmod(0o755)

        self.env = dict(self.git_env, PATH=str(self.bin), CALLS=str(self.calls))
        self.env.pop('CLAUDE_PROJECT_DIR', None)

    def run_adapter(self, payload):
        raw = payload if isinstance(payload, str) else json.dumps(payload)
        return subprocess.run(
            [str(self.bin / 'bash'), str(FORMAT_HOOK)],
            env=self.env,
            cwd=AGENTS_DIR,
            input=raw,
            capture_output=True,
            text=True,
            timeout=10,
        )

    def calls_list(self):
        if not self.calls.exists():
            return []
        parsed = []
        for line in self.calls.read_text().splitlines():
            cwd_str, arg_str = line.split('|', 1)
            parsed.append((Path(cwd_str).resolve(), arg_str))
        return parsed

    def test_formats_rust_file_from_path_arg(self):
        rs = self.repo / 'src/lib.rs'
        rs.parent.mkdir(parents=True)
        rs.write_text('fn main() {}\n')

        res = self.run_adapter({
            'hookEventName': 'PostToolUse',
            'toolCall': {'id': 't1', 'name': 'edit_file', 'args': {'Path': str(rs)}},
            'cwd': str(self.repo),
        })
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(json.loads(res.stdout), {})
        self.assertEqual(self.calls_list(), [(self.repo.resolve(), str(rs))])

    def test_formats_relative_target_file_from_cwd_and_subdir(self):
        rs = self.repo / 'src/main.rs'
        rs.parent.mkdir(parents=True)
        rs.write_text('fn main() {}\n')

        # Relative to cwd (repo root)
        res = self.run_adapter({
            'hookEventName': 'PostToolUse',
            'toolCall': {'id': 't2', 'name': 'write_to_file', 'args': {'TargetFile': 'src/main.rs'}},
            'cwd': str(self.repo),
        })
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(json.loads(res.stdout), {})

        # Relative to repo root when cwd is a subdirectory
        subdir = self.repo / 'docs'
        subdir.mkdir()
        res2 = self.run_adapter({
            'hookEventName': 'PostToolUse',
            'toolCall': {
                'id': 't3',
                'name': 'replace_file_content',
                'args': {'TargetFile': 'src/main.rs'},
            },
            'cwd': str(subdir),
        })
        self.assertEqual(res2.returncode, 0, res2.stderr)
        self.assertEqual(json.loads(res2.stdout), {})
        self.assertEqual(
            self.calls_list(),
            [(self.repo.resolve(), 'src/main.rs'), (self.repo.resolve(), 'src/main.rs')],
        )

    def test_falls_back_past_empty_path_and_empty_cwd_to_workspace_paths(self):
        rs = self.repo / 'src/fallback.rs'
        rs.parent.mkdir(parents=True)
        rs.write_text('fn f() {}\n')

        res = self.run_adapter({
            'hookEventName': 'PostToolUse',
            'toolCall': {
                'id': 't4',
                'name': 'write_to_file',
                'args': {'Path': '', 'TargetFile': 'src/fallback.rs'},
            },
            'cwd': '',
            'workspacePaths': [str(self.repo)],
        })
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(json.loads(res.stdout), {})
        self.assertEqual(self.calls_list(), [(self.repo.resolve(), 'src/fallback.rs')])

    def test_skips_non_rust_files_and_failed_tool_calls(self):
        md = self.repo / 'README.md'
        md.write_text('# hi\n')
        rs = self.repo / 'lib.rs'
        rs.write_text('fn f() {}\n')

        res_md = self.run_adapter({
            'hookEventName': 'PostToolUse',
            'toolCall': {'id': 't1', 'name': 'edit_file', 'args': {'Path': str(md)}},
            'cwd': str(self.repo),
        })
        res_err = self.run_adapter({
            'hookEventName': 'PostToolUse',
            'toolCall': {'id': 't2', 'name': 'edit_file', 'args': {'Path': str(rs)}},
            'error': 'Target not found',
            'cwd': str(self.repo),
        })
        self.assertEqual(res_md.returncode, 0)
        self.assertEqual(json.loads(res_md.stdout), {})
        self.assertEqual(res_err.returncode, 0)
        self.assertEqual(json.loads(res_err.stdout), {})
        self.assertEqual(self.calls_list(), [])

    def test_fails_open_when_jq_missing_or_stdin_empty_or_invalid(self):
        for raw in ('', 'not json'):
            with self.subTest(raw=raw):
                res = self.run_adapter(raw)
                self.assertEqual(res.returncode, 0)
                self.assertEqual(json.loads(res.stdout), {})

        (self.bin / 'jq').unlink()
        res_no_jq = self.run_adapter({'toolCall': {'args': {'Path': 'src/lib.rs'}}})
        self.assertEqual(res_no_jq.returncode, 0)
        self.assertEqual(json.loads(res_no_jq.stdout), {})
        self.assertEqual(self.calls_list(), [])


class StopHookAdapterTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='agy-stop-hook-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / 'repo with spaces'
        self.repo.mkdir()
        self.git_env = make_git_env()
        run_git(self.repo, self.git_env, 'init', '-q', '-b', 'main')

        self.bin = self.root / 'bin'
        self.bin.mkdir()
        symlink_tools(
            self.bin,
            ('bash', 'cat', 'cut', 'dirname', 'git', 'grep', 'head', 'jq', 'mkdir', 'mktemp', 'mv', 'rm', 'sed'),
        )

        self.calls = self.root / 'hook-calls'
        self.mock_hook = self.root / 'mock-stop-hook.sh'
        self.mock_hook.write_text(
            '#!/bin/bash\n'
            'body="$(cat)"\n'
            'printf "%s|%s\\n" "${CLAUDE_PROJECT_DIR:-}" "$body" >> "$CALLS"\n'
            'case "$MODE" in\n'
            '  clean) exit 0 ;;\n'
            '  block) echo "Please fix snapshot drift" >&2; echo "ignored stdout"; exit 2 ;;\n'
            '  block-empty) exit 2 ;;\n'
            '  skip) echo "Check skipped: offline" >&2; exit 0 ;;\n'
            '  crash) echo "unexpected crash" >&2; exit 1 ;;\n'
            'esac\n'
        )
        self.mock_hook.chmod(0o755)

        self.env = dict(self.git_env, PATH=str(self.bin), CALLS=str(self.calls), MODE='clean')
        self.env.pop('CLAUDE_PROJECT_DIR', None)

    def run_adapter(self, target_hook, payload, cwd=None):
        raw = payload if isinstance(payload, str) else json.dumps(payload)
        cmd = [str(self.bin / 'bash'), str(STOP_ADAPTER)]
        if target_hook is not None:
            cmd.append(str(target_hook))
        return subprocess.run(
            cmd,
            env=self.env,
            cwd=cwd or AGENTS_DIR,
            input=raw,
            capture_output=True,
            text=True,
            timeout=10,
        )

    def call_lines(self):
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def test_translates_exit_2_to_continue_with_reason(self):
        self.env['MODE'] = 'block'
        res = self.run_adapter(
            self.mock_hook,
            {
                'hookEventName': 'Stop',
                'terminationReason': 'NO_TOOL_CALL',
                'continuationActive': False,
                'cwd': str(self.repo),
            },
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stderr, '')
        out = json.loads(res.stdout)
        self.assertEqual(out, {'decision': 'continue', 'reason': 'Please fix snapshot drift'})
        self.assertEqual(len(self.call_lines()), 1)
        project_dir, forwarded_json = self.call_lines()[0].split('|', 1)
        self.assertEqual(Path(project_dir).resolve(), self.repo.resolve())
        self.assertEqual(json.loads(forwarded_json), {'stop_hook_active': False})

    def test_translates_exit_0_skip_empty_block_and_crash_to_allow(self):
        cases = (
            ('clean', ''),
            ('block-empty', ''),
            ('skip', 'Check skipped: offline'),
            ('crash', 'unexpected crash'),
        )
        for mode, expect_stderr in cases:
            with self.subTest(mode=mode):
                self.env['MODE'] = mode
                res = self.run_adapter(
                    self.mock_hook,
                    {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
                )
                self.assertEqual(res.returncode, 0)
                self.assertEqual(json.loads(res.stdout), {'decision': 'allow'})
                if expect_stderr:
                    self.assertIn(expect_stderr, res.stderr)
                else:
                    self.assertEqual(res.stderr, '')

    def test_skips_when_continuation_active_or_non_normal_termination(self):
        self.env['MODE'] = 'block'
        cases = [
            {'continuationActive': True, 'terminationReason': 'NO_TOOL_CALL'},
            {'stop_hook_active': True, 'terminationReason': 'NO_TOOL_CALL'},
            {'continuationActive': False, 'terminationReason': 'USER_CANCELED'},
            {'continuationActive': False, 'terminationReason': 'ERROR'},
            {'continuationActive': False, 'terminationReason': 'MAX_INVOCATIONS'},
        ]
        for payload in cases:
            with self.subTest(payload=payload):
                payload_with_cwd = dict(payload, cwd=str(self.repo))
                res = self.run_adapter(self.mock_hook, payload_with_cwd)
                self.assertEqual(res.returncode, 0)
                self.assertEqual(json.loads(res.stdout), {'decision': 'allow'})
        self.assertEqual(self.call_lines(), [])

    def test_falls_back_to_workspace_paths_when_cwd_empty_or_missing(self):
        for payload in (
            {'hookEventName': 'Stop', 'cwd': '', 'workspacePaths': [str(self.repo)]},
            {'hookEventName': 'Stop', 'cwd': str(self.root / 'nonexistent'), 'workspacePaths': [str(self.repo)]},
            {'hookEventName': 'Stop', 'workspacePaths': [str(self.repo)]},
        ):
            with self.subTest(payload=payload):
                if self.calls.exists():
                    self.calls.unlink()
                res = self.run_adapter(self.mock_hook, payload)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(res.stdout), {'decision': 'allow'})
                project_dir, _ = self.call_lines()[0].split('|', 1)
                self.assertEqual(Path(project_dir).resolve(), self.repo.resolve())

    def test_resolves_worktree_root_from_subdirectory_cwd(self):
        # Commit once so a worktree can be added.
        (self.repo / 'README.md').write_text('# fixture\n')
        run_git(self.repo, self.git_env, 'add', 'README.md')
        run_git(self.repo, self.git_env, 'commit', '-q', '-m', 'init')

        worktree = self.root / 'other worktree'
        run_git(self.repo, self.git_env, 'worktree', 'add', '-q', '-b', 'wt', str(worktree))
        subdir = worktree / 'nested/dir'
        subdir.mkdir(parents=True)

        res = self.run_adapter(
            self.mock_hook,
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(subdir)},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(json.loads(res.stdout), {'decision': 'allow'})
        project_dir, _ = self.call_lines()[0].split('|', 1)
        self.assertEqual(Path(project_dir).resolve(), worktree.resolve())

    def test_fails_open_on_missing_arg_non_executable_empty_stdin_bad_json_or_missing_jq(self):
        res_no_arg = self.run_adapter(None, {'cwd': str(self.repo)})
        self.assertEqual(res_no_arg.returncode, 0)
        self.assertEqual(json.loads(res_no_arg.stdout), {'decision': 'allow'})

        res_missing = self.run_adapter(self.root / 'does-not-exist.sh', {'cwd': str(self.repo)})
        self.assertEqual(res_missing.returncode, 0)
        self.assertEqual(json.loads(res_missing.stdout), {'decision': 'allow'})

        non_exec = self.root / 'not-exec.sh'
        non_exec.write_text('#!/bin/bash\nexit 2\n')
        non_exec.chmod(0o644)
        res_non_exec = self.run_adapter(non_exec, {'cwd': str(self.repo)})
        self.assertEqual(res_non_exec.returncode, 0)
        self.assertEqual(json.loads(res_non_exec.stdout), {'decision': 'allow'})

        res_dir = self.run_adapter(self.repo, {'cwd': str(self.repo)})
        self.assertEqual(res_dir.returncode, 0)
        self.assertEqual(json.loads(res_dir.stdout), {'decision': 'allow'})

        for raw in ('', 'not json'):
            with self.subTest(raw=raw):
                res = self.run_adapter(self.mock_hook, raw)
                self.assertEqual(res.returncode, 0)
                self.assertEqual(json.loads(res.stdout), {'decision': 'allow'})

        (self.bin / 'jq').unlink()
        res_no_jq = self.run_adapter(self.mock_hook, {'cwd': str(self.repo)})
        self.assertEqual(res_no_jq.returncode, 0)
        self.assertEqual(json.loads(res_no_jq.stdout), {'decision': 'allow'})
        self.assertEqual(self.call_lines(), [])

    def test_end_to_end_check_snapshots_hook(self):
        cli_file = self.repo / 'src/cli/example.rs'
        cli_file.parent.mkdir(parents=True)
        cli_file.write_text('pub struct Cmd;\n\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n')
        snap_file = self.repo / 'tests/snapshots/help.snap'
        snap_file.parent.mkdir(parents=True)
        snap_file.write_text('v1\n')
        run_git(self.repo, self.git_env, 'add', '.')
        run_git(self.repo, self.git_env, 'commit', '-q', '-m', 'init')

        # Test-only edit below #[cfg(test)] -> allow
        cli_file.write_text('pub struct Cmd;\n\n#[cfg(test)]\nmod tests {\n    fn t() { assert!(true); }\n}\n')
        res_test_only = self.run_adapter(
            '../.claude/hooks/check-snapshots.sh',
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
        )
        self.assertEqual(res_test_only.returncode, 0, res_test_only.stderr)
        self.assertEqual(json.loads(res_test_only.stdout), {'decision': 'allow'})

        # Surface edit above #[cfg(test)] without snapshot update -> continue
        cli_file.write_text('pub struct Cmd { pub flag: bool }\n\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n')
        res_drift = self.run_adapter(
            '../.claude/hooks/check-snapshots.sh',
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
        )
        self.assertEqual(res_drift.returncode, 0, res_drift.stderr)
        out = json.loads(res_drift.stdout)
        self.assertEqual(out['decision'], 'continue')
        self.assertIn('CLI surface changed', out['reason'])
        self.assertIn('src/cli/example.rs', out['reason'])

        # Updating snapshot resolves drift -> allow
        snap_file.write_text('v2\n')
        res_fixed = self.run_adapter(
            '../.claude/hooks/check-snapshots.sh',
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
        )
        self.assertEqual(res_fixed.returncode, 0, res_fixed.stderr)
        self.assertEqual(json.loads(res_fixed.stdout), {'decision': 'allow'})

    def test_end_to_end_check_commit_messages_hook(self):
        tree = run_git(self.repo, self.git_env, 'hash-object', '-t', 'tree', '--stdin', input='')
        sha = run_git(self.repo, self.git_env, 'commit-tree', tree, '-m', 'fixture')
        run_git(self.repo, self.git_env, 'update-ref', 'HEAD', sha)

        fake_cli = self.bin / 'omni-dev'
        fake_cli.write_text(
            '#!/bin/bash\n'
            'case "$OMNI_MODE" in\n'
            '  clean) echo \'{"commits":[],"summary":{"error_count":0,"warning_count":0}}\'; exit 0 ;;\n'
            '  error) echo \'{"commits":[{"issues":[{"severity":"error","rule":"scope"}]}],"summary":{"error_count":1,"warning_count":0}}\'; exit 1 ;;\n'
            '  cred) echo "credentials unavailable" >&2; exit 1 ;;\n'
            'esac\n'
        )
        fake_cli.chmod(0o755)
        self.env['AI_SCRATCH'] = str(self.root / 'scratch')

        # Validation error -> decision: continue
        self.env['OMNI_MODE'] = 'error'
        res_err = self.run_adapter(
            '../.claude/hooks/check-commit-messages.sh',
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
        )
        self.assertEqual(res_err.returncode, 0, res_err.stderr)
        out = json.loads(res_err.stdout)
        self.assertEqual(out['decision'], 'continue')
        self.assertIn('commit-twiddle', out['reason'])

        # Infrastructure failure -> fail open (decision: allow + stderr diagnostic)
        self.env['OMNI_MODE'] = 'cred'
        res_cred = self.run_adapter(
            '../.claude/hooks/check-commit-messages.sh',
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
        )
        self.assertEqual(res_cred.returncode, 0)
        self.assertEqual(json.loads(res_cred.stdout), {'decision': 'allow'})
        self.assertIn('check skipped', res_cred.stderr)

        # Clean -> decision: allow, empty stderr
        self.env['OMNI_MODE'] = 'clean'
        res_clean = self.run_adapter(
            '../.claude/hooks/check-commit-messages.sh',
            {'hookEventName': 'Stop', 'terminationReason': 'NO_TOOL_CALL', 'cwd': str(self.repo)},
        )
        self.assertEqual(res_clean.returncode, 0, res_clean.stderr)
        self.assertEqual(json.loads(res_clean.stdout), {'decision': 'allow'})
        self.assertEqual(res_clean.stderr, '')


if __name__ == '__main__':
    unittest.main(verbosity=2)
