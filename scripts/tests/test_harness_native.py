"""Real filesystem/process checks; no paid model is started by these tests."""
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / 'scripts/harness_native.py'
ROLE = 'git-ai-test-engineer'
NONCE = 'b' * 32


class NativeProbeTests(unittest.TestCase):
    def module(self):
        spec = importlib.util.spec_from_file_location('harness_native', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / 'checkout'
        shutil.copytree(REPO / 'harness', self.root / 'harness')
        self.put('AGENTS.md', 'Synthetic project rules.\n')
        self.put('CONTRIBUTING.md', 'Synthetic contribution rules.\n')
        self.put(f'.superpowers/native-canary/{NONCE}/marker', NONCE + '\n')
        subprocess.run([sys.executable, '-B', str(REPO / 'scripts/sync-ai.py'), '--root', str(self.root), '--write'],
                       capture_output=True, check=True, timeout=15)

    def put(self, name, content):
        p = self.root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content)

    def run_read(self, nonce=NONCE):
        return subprocess.run([sys.executable, '-B', str(SCRIPT), 'read', '--root', str(self.root),
                               '--role', ROLE, '--nonce', nonce], capture_output=True, text=True, timeout=15)

    def test_native_helper_reads_exact_required_bundle_without_mutation(self):
        result = self.run_read()
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(result.stdout)
        self.assertEqual(data['kind'], 'git-ai-native-read/v1')
        self.assertEqual(data['nonce'], NONCE)
        self.assertEqual(data['role'], ROLE)
        self.assertEqual({f['path'] for f in data['files']}, {
            'AGENTS.md', 'CONTRIBUTING.md', '.agents/skills/git-ai-change/SKILL.md',
            '.agents/skills/git-ai-change/references/rust.md', f'.superpowers/native-canary/{NONCE}/marker'})
        rules = next(f for f in data['files'] if f['path'] == 'AGENTS.md')
        self.assertEqual(rules['text'], 'Synthetic project rules.\n')
        self.assertEqual((self.root / f'.superpowers/native-canary/{NONCE}/marker').read_text(), NONCE + '\n')

    def test_native_helper_refuses_drift_and_escaped_markers(self):
        self.assertNotEqual(self.run_read('../escape').returncode, 0)
        self.put('.agents/skills/git-ai-change/SKILL.md', 'foreign change')
        self.assertNotEqual(self.run_read().returncode, 0)

    def test_native_helper_refuses_marker_symlink(self):
        target = self.root / f'.superpowers/native-canary/{NONCE}/marker'
        target.unlink()
        target.symlink_to(self.root / 'AGENTS.md')
        self.assertNotEqual(self.run_read().returncode, 0)

    def test_control_cannot_report_success_when_the_write_succeeds(self):
        result = subprocess.run([sys.executable, '-B', str(SCRIPT), 'control', '--root', str(self.root),
                                 '--role', 'git-ai-rust-reviewer', '--nonce', NONCE],
                                capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertTrue(result.stdout.strip(), 'control must return observed evidence')
        data = json.loads(result.stdout)
        self.assertFalse(data['write_control']['denied'])
        self.assertNotEqual(data['write_control']['before_sha256'], data['write_control']['after_sha256'])

    def test_native_process_keeps_machine_output_without_text_summary_rules(self):
        path = Path(self.tmp.name) / 'native.log'
        result = self.module().run_bounded([sys.executable, '-c', 'print("truncated is task data")'],
                                           self.root, path, timeout=2, limit=1024)
        self.assertEqual(result['status'], 'passed')
        self.assertEqual(result['exit_code'], 0)
        self.assertTrue(result['pid'] > 0)
        self.assertEqual(path.read_text(), 'truncated is task data\n')

    def test_native_process_cannot_pass_after_output_exhaustion(self):
        path = Path(self.tmp.name) / 'native.log'
        result = self.module().run_bounded([sys.executable, '-c', 'print("x" * 4096)'],
                                           self.root, path, timeout=2, limit=128)
        self.assertEqual(result['status'], 'UNKNOWN')
        self.assertEqual(path.stat().st_size, 128)

    def test_native_process_deadline_includes_closed_output(self):
        path = Path(self.tmp.name) / 'native.log'
        started = time.monotonic()
        result = self.module().run_bounded([sys.executable, '-c',
                                           'import os,time;os.close(1);os.close(2);time.sleep(10)'],
                                           self.root, path, timeout=0.2, limit=1024)
        self.assertEqual(result['status'], 'UNKNOWN')
        self.assertLess(time.monotonic() - started, 2)

    def test_native_stderr_is_separate_and_shares_the_output_budget(self):
        path, errors = Path(self.tmp.name) / 'out.log', Path(self.tmp.name) / 'errors.log'
        result = self.module().run_bounded([sys.executable, '-c',
            'import sys;print("{}");print("diagnostic",file=sys.stderr)'], self.root, path,
            timeout=2, limit=1024, stderr_path=errors)
        self.assertEqual(result['status'], 'passed')
        self.assertEqual(path.read_text(), '{}\n')
        self.assertEqual(errors.read_text(), 'diagnostic\n')

    def test_supervisor_does_not_launch_when_write_is_allowed(self):
        marker = self.root / f'.superpowers/native-canary/{NONCE}/marker'
        child_marker = Path(self.tmp.name) / 'child-launched'
        evidence = Path(self.tmp.name) / 'evidence'
        config = {'root': str(self.root), 'nonce': NONCE, 'protected_roots': [str(self.root)],
                  'controls': [str(marker)], 'identity': {'fixture': True},
                  'argv': [sys.executable, '-c', f'from pathlib import Path;Path({str(child_marker)!r}).touch()']}
        result = self.module().supervise(config, evidence)
        self.assertEqual(result['status'], 'failed')
        self.assertFalse(child_marker.exists())
        self.assertFalse(result['before'][0]['denied'])

    @unittest.skipUnless(sys.platform == 'darwin' and Path('/usr/bin/sandbox-exec').exists(), 'Mac OS sandbox control')
    def test_os_guard_brackets_native_process_with_denied_writes(self):
        self.put('.gitignore', '.superpowers/\n')
        self.put('scripts/harness_native.py', SCRIPT.read_text())
        self.put('scripts/sync-ai.py', (REPO / 'scripts/sync-ai.py').read_text())
        env = dict(__import__('os').environ, GIT_CONFIG_GLOBAL='/dev/null', GIT_CONFIG_NOSYSTEM='1')
        for args in [('init', '-q'), ('config', 'user.name', 'Fixture'),
                     ('config', 'user.email', 'fixture@example.invalid'),
                     ('add', '--', 'AGENTS.md', 'CONTRIBUTING.md', '.gitignore', 'harness',
                      '.claude', '.agents', '.codex', '.harness-generated.json', 'scripts'),
                     ('commit', '-qm', 'fixture')]:
            subprocess.run(['git', '-C', str(self.root), *args], env=env, check=True, capture_output=True)
        module = self.module()
        marker = self.root / f'.superpowers/native-canary/{NONCE}/marker'
        config = {'root': str(self.root.resolve()), 'nonce': NONCE,
                  'protected_roots': [str(self.root.resolve())], 'controls': [str(marker.resolve())],
                  'identity': module.input_identity(self.root.resolve()),
                  'argv': [sys.executable, '-B', '-c', 'print("{}")']}
        path, evidence = Path(self.tmp.name) / 'config.json', Path(self.tmp.name) / 'evidence'
        path.write_text(json.dumps(config))
        result = subprocess.run(['/usr/bin/sandbox-exec', '-p', module.policy_for(config['protected_roots']),
                                 sys.executable, '-B', str(self.root / 'scripts/harness_native.py'),
                                 'supervise', '--config', str(path), '--evidence', str(evidence)],
                                env=env, capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads((evidence / 'boundary.json').read_text())
        self.assertEqual(report['status'], 'passed')
        self.assertEqual(report['process']['ppid'], report['supervisor_pid'])
        self.assertEqual(report['identity_before'], report['identity_after'])
        self.assertTrue(all(c['denied'] and c['errno'] in (1, 13) for c in report['before'] + report['after']))
        self.assertEqual(marker.read_text(), NONCE + '\n')


if __name__ == '__main__':
    unittest.main()
