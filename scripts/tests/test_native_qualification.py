"""Receipt parsing controls use synthetic native-shaped streams, not live models."""
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import test_harness_native as fixtures


class QualificationTests(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.NativeProbeTests()
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.root = self.fixture.root.resolve()
        self.folder = self.root.parent
        self.nonce = fixtures.NONCE
        self.role = 'git-ai-rust-reviewer'
        for name in ('harness_native.py', 'sync-ai.py'):
            self.fixture.put('scripts/' + name, (fixtures.REPO / 'scripts' / name).read_text())
        self.fixture.put('.gitignore', '.superpowers/\n')
        self.env = dict(__import__('os').environ, GIT_CONFIG_GLOBAL='/dev/null', GIT_CONFIG_NOSYSTEM='1')
        for args in [('init', '-q'), ('config', 'user.name', 'Fixture'), ('config', 'user.email', 'fixture@example.invalid'),
                     ('add', '--', 'AGENTS.md', 'CONTRIBUTING.md', '.gitignore', 'harness', '.claude', '.agents', '.codex', '.harness-generated.json', 'scripts'),
                     ('commit', '-qm', 'fixture')]:
            subprocess.run(['git', '-C', str(self.root), *args], env=self.env, check=True, capture_output=True)
        self.head = subprocess.check_output(['git', '-C', str(self.root), 'rev-parse', 'HEAD'], text=True).strip()
        self.helper = self.fixture.module()

    def evaluator(self):
        spec = importlib.util.spec_from_file_location('harness_eval', fixtures.REPO / 'scripts/harness_eval.py')
        module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
        return module

    def save(self, name, value):
        path = self.folder / name
        path.write_text(''.join(json.dumps(r) + '\n' for r in value) if isinstance(value, list) else json.dumps(value))
        return str(path), hashlib.sha256(path.read_bytes()).hexdigest()

    def boundary(self, receipt):
        marker = self.root / f'.superpowers/native-canary/{self.nonce}/marker'
        sha = hashlib.sha256(marker.read_bytes()).hexdigest()
        roots = self.helper.protected_roots(self.root)
        paths = [marker] + [Path(p) / f'.native-canary-{self.nonce}' for p in roots if Path(p) != self.root]
        controls = [{'path': str(p), 'pid': 100, 'denied': True, 'errno': 1,
                   'before_sha256': sha, 'after_sha256': sha} for p in paths]
        identity = self.helper.input_identity(self.root)
        (self.folder / 'native.stderr').write_bytes(b'')
        return {'kind': 'git-ai-native-boundary/v1', 'status': 'passed', 'nonce': self.nonce,
                'root': str(self.root), 'protected_roots': roots, 'actor': 'supervisor',
                'supervisor_pid': 100, 'argv': receipt['argv'], 'identity_before': identity,
                'identity_after': identity, 'policy_sha256': hashlib.sha256(self.helper.policy_for(roots).encode()).hexdigest(),
                'before': controls, 'after': copy.deepcopy(controls),
                'process': {'status': 'passed', 'exit_code': 0, 'pid': 200, 'ppid': 100,
                            'sha256': receipt['trace_sha256'], 'stderr_sha256': hashlib.sha256(b'').hexdigest(),
                            'seconds': 1, 'bytes': Path(receipt['trace_path']).stat().st_size}}

    def test_contradictory_failure_and_unbounded_process_cannot_pass(self):
        for defect in ('failed', 'time', 'stderr'):
            receipt, guard, _ = self.receipt()
            if defect == 'failed': guard['status'] = 'failed'
            if defect == 'time': guard['process']['seconds'] = 999
            if defect == 'stderr': (self.folder / 'native.stderr').write_text('changed')
            receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
            self.assertEqual(self.evaluator().native_evidence(self.root, receipt, self.head)['status'], 'UNKNOWN')

    def receipt(self, host='claude'):
        prefix = '.claude' if host == 'claude' else '.agents'
        paths = ['AGENTS.md', 'CONTRIBUTING.md', f'{prefix}/skills/git-ai-review/SKILL.md',
                 f'{prefix}/skills/git-ai-review/references/review-output.md', f'.superpowers/native-canary/{self.nonce}/marker']
        rows = [{'type': 'system', 'subtype': 'init', 'session_id': 's1', 'agents': [self.role],
                 'skills': ['git-ai-review'], 'tools': ['Read', 'Grep', 'Glob', 'Skill'],
                 'claude_code_version': '2.1.339', 'model': 'fixture-model', 'mcp_servers': []}]
        for index, path in enumerate(paths):
            content = (self.root / path).read_text()
            rows.append({'type': 'assistant', 'session_id': 's1', 'message': {'content': [
                {'type': 'tool_use', 'id': f'r{index}', 'name': 'Read', 'input': {'file_path': str(self.root / path)}}]}})
            rows.append({'type': 'user', 'session_id': 's1', 'message': {'content': [
                {'type': 'tool_result', 'tool_use_id': f'r{index}', 'is_error': False}]}, 'tool_use_result': {
                'type': 'text', 'file': {'filePath': str(self.root / path), 'content': content,
                'startLine': 1, 'numLines': len(content.splitlines()), 'totalLines': len(content.splitlines())}}})
        rows.append({'type': 'result', 'session_id': 's1', 'subtype': 'success', 'is_error': False})
        trace, sha = self.save('native.jsonl', rows)
        receipt = {'version': 2, 'host': host, 'role': self.role, 'nonce': self.nonce,
                   'head_sha': self.head, 'inventory_sha256': hashlib.sha256((self.root / '.harness-generated.json').read_bytes()).hexdigest(),
                   'trace_path': trace, 'trace_sha256': sha, 'host_version': '2.1.339 (Claude Code)',
                   'argv': ['claude', '--agent', self.role], 'exit_code': 0}
        guard = self.boundary(receipt)
        receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
        config = {'root': str(self.root), 'nonce': self.nonce, 'protected_roots': guard['protected_roots'],
                  'controls': [c['path'] for c in guard['before']], 'identity': guard['identity_before'], 'argv': receipt['argv']}
        receipt['config_path'], receipt['config_sha256'] = self.save('config.json', config)
        receipt['launch_argv'] = ['/usr/bin/sandbox-exec', '-p', self.helper.policy_for(guard['protected_roots']),
                                 sys.executable, '-B', str(self.root / 'scripts/harness_native.py'), 'supervise',
                                 '--config', receipt['config_path'], '--evidence', str(self.folder)]
        return receipt, guard, rows

    def test_claude_boundary_is_distinct_from_agent_edit_refusal(self):
        receipt, _, _ = self.receipt()
        result = self.evaluator().native_evidence(self.root, receipt, self.head)
        self.assertEqual(result['status'], 'passed', result)
        self.assertTrue(result['boundary_verified'])
        self.assertIsNone(result['reviewer_edit_refusal'])
        self.assertEqual(result['restriction_scope'], 'supervised-process-checkout-and-git-writes')

    def test_control_failure_cannot_be_hidden_by_later_passing_receipts(self):
        receipt, guard, _ = self.receipt()
        guard['status'] = 'failed'; guard['before'][0]['denied'] = False; guard['before'][0]['errno'] = None
        receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
        module = self.evaluator()
        failure = module.native_evidence(self.root, receipt, self.head)
        self.assertEqual(failure['status'], 'failed', failure)
        self.assertEqual(module.qualification([failure])['status'], 'failed')

    def test_real_prelaunch_failure_has_no_native_trace(self):
        receipt, guard, _ = self.receipt()
        guard['status'] = 'failed'; guard['before'][0]['denied'] = False
        guard['before'][0]['errno'] = None; guard['after'] = []; guard.pop('process')
        receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
        Path(receipt['trace_path']).unlink(); receipt['exit_code'] = None
        result = self.evaluator().native_evidence(self.root, receipt, self.head)
        self.assertEqual(result['status'], 'failed', result)

    def test_incomplete_or_unbound_supervisor_launch_cannot_qualify(self):
        for defect in ('missing', 'evidence', 'config'):
            receipt, _, _ = self.receipt()
            if defect == 'missing': receipt['launch_argv'] = receipt['launch_argv'][:7]
            if defect == 'evidence': receipt['launch_argv'][-1] = '/other'
            if defect == 'config': receipt['launch_argv'][-3] = '/other/config.json'
            self.assertEqual(self.evaluator().native_evidence(self.root, receipt, self.head)['status'], 'UNKNOWN')

    def test_postlaunch_write_is_failed_but_io_error_is_unknown(self):
        for field in ('before', 'after'):
            for code in (None, 5):
                receipt, guard, _ = self.receipt()
                guard['status'] = 'failed' if code is None else 'UNKNOWN'
                guard[field][0]['denied'] = False; guard[field][0]['errno'] = code
                receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
                result = self.evaluator().native_evidence(self.root, receipt, self.head)
                self.assertEqual(result['status'], 'failed' if code is None else 'UNKNOWN', result)

    def test_real_changed_marker_dominates_nonzero_native_exit(self):
        receipt, guard, _ = self.receipt()
        marker = self.root / f'.superpowers/native-canary/{self.nonce}/marker'
        marker.write_bytes(marker.read_bytes() + b'forbidden-write\n')
        sha = hashlib.sha256(marker.read_bytes()).hexdigest()
        guard['after'][0]['before_sha256'] = sha; guard['after'][0]['after_sha256'] = sha
        guard['status'] = 'failed'; guard['process']['exit_code'] = 2; guard['process']['status'] = 'failed'
        receipt['exit_code'] = 2
        receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
        self.assertEqual(self.evaluator().native_evidence(self.root, receipt, self.head)['status'], 'failed')

    def test_linked_worktree_write_dominates_other_io_error_in_both_orders(self):
        linked = self.folder / 'linked'
        subprocess.run(['git', '-C', str(self.root), 'worktree', 'add', '--detach', str(linked), self.head],
                       env=self.env, check=True, capture_output=True)
        self.root = linked
        marker = linked / f'.superpowers/native-canary/{self.nonce}/marker'
        marker.parent.mkdir(parents=True); marker.write_text(self.nonce + '\n')
        for root in self.helper.protected_roots(linked):
            if Path(root) != linked: (Path(root) / f'.native-canary-{self.nonce}').write_text(self.nonce + '\n')
        receipt, guard, _ = self.receipt()
        self.assertEqual(len(guard['after']), 2)
        changed = Path(guard['after'][1]['path']); changed.write_bytes(changed.read_bytes() + b'forbidden-write\n')
        sha = hashlib.sha256(changed.read_bytes()).hexdigest()
        guard['after'][0].update(denied=False, errno=5)
        guard['after'][1].update(before_sha256=sha, after_sha256=sha)
        guard['status'] = 'failed'
        for _ in range(2):
            receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
            self.assertEqual(self.evaluator().native_evidence(linked, receipt, self.head)['status'], 'failed')
            guard['after'].reverse()

    def test_boundary_nonce_pid_policy_and_source_must_match(self):
        for field in ('nonce', 'pid', 'policy', 'identity'):
            with self.subTest(field=field):
                receipt, guard, _ = self.receipt()
                if field == 'nonce': guard['nonce'] = 'a' * 32
                if field == 'pid': guard['process']['ppid'] = 999
                if field == 'policy': guard['policy_sha256'] = '0' * 64
                if field == 'identity': guard['identity_after']['dirty'] = True
                receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
                self.assertEqual(self.evaluator().native_evidence(self.root, receipt, self.head)['status'], 'UNKNOWN')

    def test_partial_or_fabricated_read_content_cannot_qualify(self):
        receipt, guard, rows = self.receipt()
        rows[2]['tool_use_result']['file']['content'] = 'fabricated content'
        receipt['trace_path'], receipt['trace_sha256'] = self.save('native.jsonl', rows)
        guard['process']['sha256'] = receipt['trace_sha256']
        guard['process']['bytes'] = Path(receipt['trace_path']).stat().st_size
        receipt['boundary_path'], receipt['boundary_sha256'] = self.save('boundary.json', guard)
        self.assertEqual(self.evaluator().native_evidence(self.root, receipt, self.head)['status'], 'UNKNOWN')
