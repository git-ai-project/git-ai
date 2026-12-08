"""Behavior tests use real Git and Task, with tiny deterministic task bodies."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / 'contribution_preflight.py'
TASK = os.environ.get('PREFLIGHT_TEST_TASK') or shutil.which('task')


class PreflightTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not TASK or not Path(TASK).is_file():
            raise RuntimeError('Task is required on PATH or in PREFLIGHT_TEST_TASK')

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.repo = self.root / 'repo'
        self.repo.mkdir()
        self.env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_CONFIG_NOSYSTEM='1', GIT_TRACE2_EVENT='0',
                        GIT_TRACE2='0', GIT_TRACE2_PERF='0')
        for name in ('GIT_DIR', 'GIT_WORK_TREE', 'GIT_INDEX_FILE'):
            self.env.pop(name, None)
        self.git('init', '-q')
        self.git('config', 'user.name', 'Fixture')
        self.git('config', 'user.email', 'fixture@example.invalid')
        (self.repo / 'code.txt').write_text('original\n')
        (self.repo / 'AGENTS.md').write_text('Fixture rules\n')
        (self.repo / 'CONTRIBUTING.md').write_text('Fixture contribution rules\n')
        (self.repo / 'Taskfile.yml').write_text('''version: '3'
tasks:
  fmt:
    cmds: ['python3 fixture.py fmt']
  lint:
    cmds: ['python3 fixture.py lint']
  test:
    cmds: ['python3 fixture.py test {{.TEST_FILTER}} {{.SUBTASK_BINARY_ARGS}}']
''')
        (self.repo / 'fixture.py').write_text('''import os, pathlib, subprocess, sys, time
mode = os.environ.get('FIXTURE_MODE', '')
step = sys.argv[1]
if mode == 'mutate' and step == 'fmt':
    pathlib.Path('code.txt').write_text('changed')
if mode == 'index' and step == 'fmt':
    subprocess.run(['git', 'update-index', '--chmod=+x', 'code.txt'], check=True)
if mode == 'fail' and step == 'lint':
    sys.exit(7)
if mode == 'timeout' and step == 'lint':
    time.sleep(20)
if mode == 'oversized' and step == 'lint':
    for _ in range(1025):
        sys.stdout.write('x' * 65536)
        sys.stdout.flush()
if step == 'test':
    count = 0 if mode in ('zero', 'ansi-zero') else 2
    if mode == 'ansi':
        print('contrôle validé')
    if mode.startswith('ansi'):
        print('\\x1b[0m', end='')
    if mode == 'cursor':
        print('\\x1b[2J')
    if mode == 'c1-cursor':
        print('\\u009b2J')
    if mode == 'raw-c1-cursor':
        sys.stdout.buffer.write(b'\\x9b2J\\n')
    if mode == 'invalid-byte':
        sys.stdout.buffer.write(b'\\xff\\n')
    if mode == 'backspace':
        print('\\b')
    if '--skip' in sys.argv:
        count = 1
    if mode in ('partial', 'ansi-partial'):
        print('test result: ok. 2 passed; 0 failed; ', end='')
        sys.exit(0)
    print(f'test result: ok. {count} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s')
    if mode == 'truncated':
        print('Warning: output truncated')
    if mode == 'large':
        print('x' * 200000)
''')
        self.git('add', 'code.txt', 'AGENTS.md', 'CONTRIBUTING.md', 'Taskfile.yml', 'fixture.py')
        self.git('commit', '-qm', 'fixture')

    def git(self, *args):
        return subprocess.check_output(['git', '-C', str(self.repo), *args], env=self.env)

    def run_preflight(self, *args, mode='', timeout='5'):
        return subprocess.run([sys.executable, str(SCRIPT), '--repo', str(self.repo),
                               '--task', TASK, '--timeout', timeout, *args],
                              env=dict(self.env, FIXTURE_MODE=mode),
                              capture_output=True, text=True)

    def report(self, result):
        self.assertTrue(result.stdout.strip(), result.stderr)
        path = Path(result.stdout.strip().splitlines()[-1])
        return path, json.loads(path.read_text())

    def test_pass_is_bound_to_real_head_and_revalidates(self):
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stderr)
        path, report = self.report(result)
        self.assertEqual(report['status'], 'passed')
        self.assertEqual(report['before']['head'], self.git('rev-parse', 'HEAD').decode().strip())
        self.assertEqual(report['before'], report['after'])
        self.assertEqual([r['command'][1] for r in report['steps']], ['fmt', 'lint', 'test'])
        self.assertEqual(report['steps'][-1]['tests_passed'], 2)
        self.assertTrue(path.is_relative_to(Path(self.git('rev-parse', '--absolute-git-dir').decode().strip())))
        verified = self.run_preflight('--verify', str(path))
        self.assertEqual(verified.returncode, 0, verified.stderr)

    def test_colored_summaries_revalidate_with_raw_log_hash(self):
        result = self.run_preflight(mode='ansi')
        self.assertEqual(result.returncode, 0, result.stderr)
        path, report = self.report(result)
        step = report['steps'][-1]
        data = (path.parent / step['log']).read_bytes()
        self.assertIn(b'\x1b[0mtest result:', data)
        self.assertEqual(step['sha256'], hashlib.sha256(data).hexdigest())
        self.assertEqual(step['tests_passed'], 2)
        self.assertEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_terminal_controls_cannot_hide_incomplete_runs(self):
        for mode in ('ansi-partial', 'ansi-zero', 'cursor', 'c1-cursor', 'raw-c1-cursor', 'invalid-byte', 'backspace'):
            with self.subTest(mode=mode):
                result = self.run_preflight(mode=mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.report(result)[1]['status'], 'unknown')

    def test_changed_code_rules_index_and_head_invalidate_report(self):
        for change in ('code', 'rules', 'index', 'head', 'untracked', 'mode'):
            with self.subTest(change=change):
                path, _ = self.report(self.run_preflight())
                if change == 'code':
                    (self.repo / 'code.txt').write_text('different')
                elif change == 'rules':
                    (self.repo / 'AGENTS.md').write_text('new rules')
                elif change == 'index':
                    self.git('update-index', '--chmod=+x', 'code.txt')
                elif change == 'head':
                    self.git('commit', '--allow-empty', '-qm', 'next')
                elif change == 'untracked':
                    (self.repo / 'new.txt').write_text('new')
                else:
                    (self.repo / 'code.txt').chmod(0o755)
                self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)
                self.git('reset', '--hard', '-q')
                if (self.repo / 'new.txt').exists():
                    (self.repo / 'new.txt').unlink()

    def test_no_false_success_for_failure_timeout_zero_or_truncation(self):
        for mode, status in (('fail', 'failed'), ('timeout', 'unknown'),
                             ('zero', 'unknown'), ('truncated', 'unknown'),
                             ('mutate', 'unknown'), ('index', 'unknown')):
            with self.subTest(mode=mode):
                result = self.run_preflight(mode=mode, timeout='0.5' if mode == 'timeout' else '5')
                self.assertNotEqual(result.returncode, 0)
                path, report = self.report(result)
                self.assertEqual(report['status'], status)
                self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)
                self.git('reset', '--hard', '-q')

    def test_missing_tool_and_missing_git_base_are_not_success(self):
        result = self.run_preflight('--task', str(self.root / 'missing-task'))
        self.assertNotEqual(result.returncode, 0)
        _, report = self.report(result)
        self.assertEqual(report['status'], 'unknown')
        empty = self.root / 'empty'
        empty.mkdir()
        self.assertNotEqual(self.run_preflight('--repo', str(empty)).returncode, 0)
        self.git('checkout', '--orphan', 'unborn')
        self.assertNotEqual(self.run_preflight().returncode, 0)

    def test_full_logs_and_explicit_scope_are_retained(self):
        result = self.run_preflight('--test-filter', 'one', '--test-filter', 'two', mode='large')
        self.assertEqual(result.returncode, 0, result.stderr)
        path, report = self.report(result)
        tests = report['steps'][2:]
        self.assertEqual(len(tests), 2)
        self.assertIn('TEST_FILTER=one', tests[0]['command'])
        self.assertIn('TEST_FILTER=two', tests[1]['command'])
        self.assertGreater((path.parent / tests[0]['log']).stat().st_size, 200000)
        (path.parent / tests[0]['log']).write_text('shortened')
        self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_dirty_input_is_checked_without_staging_or_restoring(self):
        (self.repo / 'code.txt').write_text('staged')
        self.git('add', 'code.txt')
        (self.repo / 'code.txt').write_text('unstaged')
        before = self.git('diff', '--cached')
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git('diff', '--cached'), before)
        self.assertEqual((self.repo / 'code.txt').read_text(), 'unstaged')

    def test_reports_cannot_be_written_into_working_files(self):
        result = self.run_preflight('--output-dir', str(self.repo / 'evidence'))
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.repo / 'evidence').exists())

    def test_omitted_steps_and_changed_harness_invalidate_report(self):
        for change in ('omitted', 'harness'):
            with self.subTest(change=change):
                path, report = self.report(self.run_preflight())
                if change == 'omitted':
                    report['steps'].pop()
                else:
                    report['harness']['version'] = 999
                path.write_text(json.dumps(report))
                self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_git_configuration_and_symlink_changes_invalidate_report(self):
        link = self.repo / 'link.txt'
        link.symlink_to('code.txt')
        strange = self.repo / 'space and\nnewline.txt'
        strange.write_text('fixture')
        path, _ = self.report(self.run_preflight())
        link.unlink()
        link.symlink_to('AGENTS.md')
        self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)
        path, _ = self.report(self.run_preflight())
        self.git('config', 'core.filemode', 'false')
        self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_external_and_ignored_symlink_targets_cannot_pass(self):
        for ignored in (False, True):
            with self.subTest(ignored=ignored):
                rules = self.repo / 'AGENTS.md'
                rules.unlink()
                if ignored:
                    target = self.repo / 'ignored.txt'
                    (self.repo / '.gitignore').write_text('ignored.txt\n')
                else:
                    target = self.root / 'external.txt'
                target.write_text('external rules')
                rules.symlink_to(target)
                result = self.run_preflight()
                self.assertNotEqual(result.returncode, 0)
                _, report = self.report(result)
                self.assertEqual(report['status'], 'unknown')

    def test_inherited_subtask_skip_does_not_reduce_requested_scope(self):
        self.env['SUBTASK_BINARY_ARGS'] = '--skip important_tests'
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stderr)
        _, report = self.report(result)
        self.assertEqual(report['steps'][-1]['tests_passed'], 2)

    def test_partial_summary_is_unknown_even_with_zero_exit(self):
        result = self.run_preflight(mode='partial')
        self.assertNotEqual(result.returncode, 0)
        _, report = self.report(result)
        self.assertEqual(report['status'], 'unknown')

    def test_output_limit_stops_command_without_passing_evidence(self):
        result = self.run_preflight(mode='oversized')
        self.assertNotEqual(result.returncode, 0)
        path, report = self.report(result)
        step = report['steps'][1]
        self.assertEqual(step['status'], 'unknown')
        self.assertIn('output limit', step['reason'])
        self.assertLessEqual((path.parent / step['log']).stat().st_size, 64 * 1024 * 1024)
        self.assertEqual(report['steps'][-1]['reason'], 'not run')

    def test_verify_recomputes_summary_and_truncation_from_logs(self):
        for content in (
            'Warning: output truncated\n',
            'test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n',
            'test result: ok. 99 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n',
        ):
            with self.subTest(content=content):
                path, report = self.report(self.run_preflight())
                step = report['steps'][-1]
                log = path.parent / step['log']
                log.write_text(content)
                step['sha256'] = hashlib.sha256(log.read_bytes()).hexdigest()
                path.write_text(json.dumps(report))
                self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_verify_rejects_symlink_logs(self):
        path, report = self.report(self.run_preflight())
        log = path.parent / report['steps'][-1]['log']
        outside = self.root / 'external.log'
        outside.write_bytes(log.read_bytes())
        log.unlink()
        log.symlink_to(outside)
        self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_verify_rejects_oversized_logs(self):
        path, report = self.report(self.run_preflight())
        step = report['steps'][-1]
        log = path.parent / step['log']
        with log.open('wb') as stream:
            stream.truncate(64 * 1024 * 1024 + 1)
        step['sha256'] = hashlib.sha256(log.read_bytes()).hexdigest()
        path.write_text(json.dumps(report))
        self.assertNotEqual(self.run_preflight('--verify', str(path)).returncode, 0)

    def test_closed_output_does_not_restart_the_command_deadline(self):
        spec = importlib.util.spec_from_file_location('preflight', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        started = time.monotonic()
        result = module.execute(
            [sys.executable, '-c',
             'import os,time;time.sleep(1.5);os.close(1);os.close(2);time.sleep(20)'],
            self.repo, self.root, 1, 2)
        self.assertEqual(result['status'], 'unknown')
        self.assertIn('timed out', result['reason'])
        self.assertLess(time.monotonic() - started, 3)

    def test_prerequisite_versions_use_target_checkout(self):
        tools = self.root / 'tools'
        tools.mkdir()
        for name in ('cargo', 'rustc'):
            tool = tools / name
            tool.write_text('#!/bin/sh\nprintf "fixture ' + name + ' at %s\\n" "${PWD##*/}"\n')
            tool.chmod(0o755)
        self.env['PATH'] = str(tools) + os.pathsep + os.environ['PATH']
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stderr)
        _, report = self.report(result)
        self.assertEqual(report['prerequisites']['rustc']['version'], 'fixture rustc at repo')
        self.assertEqual(report['prerequisites']['cargo']['version'], 'fixture cargo at repo')

    def test_linked_worktree_uses_its_own_git_directory(self):
        linked = self.root / 'linked'
        self.git('worktree', 'add', '-qb', 'linked', str(linked))
        result = self.run_preflight('--repo', str(linked))
        self.assertEqual(result.returncode, 0, result.stderr)
        path, _ = self.report(result)
        self.assertIn('/worktrees/linked/', str(path))


if __name__ == '__main__':
    unittest.main()
