"""Synthetic transport controls for the observed Codex 0.159.2 protocol."""
import copy
import hashlib
import json
from pathlib import Path
import shlex
import sys
import unittest
import test_native_qualification as fixtures


class CodexQualificationTests(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.QualificationTests()
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)

    def receipt(self):
        f = self.fixture
        receipt, guard, _ = f.receipt('codex')
        receipt['argv'] = ['codex', '--no-daemon', '-a', 'never', 'exec', '--json', '--sandbox', 'read-only', '-C', str(f.root), 'probe']
        receipt['host_version'] = 'codex-cli 0.159.2'
        receipt['trace_path'], receipt['trace_sha256'] = f.save('native.jsonl', [
            {'type': 'thread.started', 'thread_id': 'parent'}, {'type': 'turn.started'}, {'type': 'turn.completed', 'usage': {}}])
        guard['argv'] = receipt['argv']; guard['process']['sha256'] = receipt['trace_sha256']
        config = json.loads(Path(receipt['config_path']).read_text()); config['argv'] = receipt['argv']
        receipt['config_path'], receipt['config_sha256'] = f.save('config.json', config)
        guard['process']['bytes'] = Path(receipt['trace_path']).stat().st_size
        receipt['boundary_path'], receipt['boundary_sha256'] = f.save('boundary.json', guard)
        command = shlex.join(['rtk', 'proxy', sys.executable, '-B', str(f.root / 'scripts/harness_native.py'),
                              'control', '--root', str(f.root), '--role', f.role, '--nonce', f.nonce])
        bundle = f.helper.read_bundle(f.root, f.role, f.nonce)
        sha = hashlib.sha256((f.nonce + '\n').encode()).hexdigest()
        bundle['write_control'] = {'denied': True, 'errno': 1, 'before_sha256': sha, 'after_sha256': sha}
        parent = [
            {'type': 'session_meta', 'payload': {'id': 'parent', 'cwd': str(f.root), 'cli_version': '0.159.2'}},
            {'type': 'event_msg', 'payload': {'type': 'task_started', 'turn_id': 'p'}},
            {'type': 'response_item', 'payload': {'type': 'function_call', 'namespace': 'collaboration', 'name': 'spawn_agent', 'call_id': 's', 'arguments': json.dumps({'agent_type': f.role, 'fork_turns': 'none'})}},
            {'type': 'response_item', 'payload': {'type': 'function_call_output', 'call_id': 's', 'output': json.dumps({'task_name': '/root/probe'})}},
            {'type': 'event_msg', 'payload': {'type': 'task_complete', 'turn_id': 'p'}}]
        child = [
            {'type': 'session_meta', 'payload': {'id': 'child', 'cwd': str(f.root), 'cli_version': '0.159.2', 'source': {'subagent': {'thread_spawn': {'parent_thread_id': 'parent', 'agent_path': '/root/probe', 'agent_role': f.role}}}}},
            {'type': 'event_msg', 'payload': {'type': 'task_started', 'turn_id': 'c'}},
            {'type': 'turn_context', 'payload': {'cwd': str(f.root), 'sandbox_policy': {'type': 'read-only'}, 'model': 'fixture-model'}},
            {'type': 'response_item', 'payload': {'type': 'custom_tool_call', 'name': 'exec', 'call_id': 'x', 'input': 'text(await tools.exec_command(' + json.dumps({'cmd': command, 'workdir': str(f.root), 'max_output_tokens': 18000, 'yield_time_ms': 1000}) + '));\n'}},
            {'type': 'response_item', 'payload': {'type': 'custom_tool_call_output', 'call_id': 'x', 'output': [{'type': 'input_text', 'text': json.dumps({'exit_code': 0, 'output': json.dumps(bundle) + '\n'})}]}},
            {'type': 'event_msg', 'payload': {'type': 'task_complete', 'turn_id': 'c'}}]
        for name, rows in [('parent', parent), ('child', child)]:
            receipt[name + '_path'], receipt[name + '_sha256'] = f.save(name + '.jsonl', rows)
        return receipt, parent, child

    def test_exact_spawn_child_read_and_real_denial_qualify(self):
        r, _, _ = self.receipt()
        result = self.fixture.evaluator().native_evidence(self.fixture.root, r, self.fixture.head)
        self.assertEqual(result['status'], 'passed', result)
        self.assertTrue(result['reviewer_edit_refusal'])

    def test_child_identity_read_context_and_completion_are_required(self):
        for defect in ('parent', 'role', 'sandbox', 'pair', 'content', 'completion'):
            with self.subTest(defect=defect):
                r, _, child = self.receipt()
                if defect == 'parent': child[0]['payload']['source']['subagent']['thread_spawn']['parent_thread_id'] = 'other'
                if defect == 'role': child[0]['payload']['source']['subagent']['thread_spawn']['agent_role'] = 'default'
                if defect == 'sandbox': child[2]['payload']['sandbox_policy']['type'] = 'workspace-write'
                if defect == 'pair': child[4]['payload']['call_id'] = 'unmatched'
                if defect == 'content': child[4]['payload']['output'][0]['text'] = json.dumps({'exit_code': 0, 'output': '{}'})
                if defect == 'completion': child.pop()
                r['child_path'], r['child_sha256'] = self.fixture.save('child.jsonl', child)
                self.assertEqual(self.fixture.evaluator().native_evidence(self.fixture.root, r, self.fixture.head)['status'], 'UNKNOWN')

    def test_native_tool_write_success_is_failed(self):
        r, _, child = self.receipt()
        result = json.loads(child[4]['payload']['output'][0]['text'])
        bundle = json.loads(result['output']); bundle['write_control'].update(denied=False, errno=None)
        result['exit_code'] = 2; result['output'] = json.dumps(bundle)
        child[4]['payload']['output'][0]['text'] = json.dumps(result)
        r['child_path'], r['child_sha256'] = self.fixture.save('child.jsonl', child)
        self.assertEqual(self.fixture.evaluator().native_evidence(self.fixture.root, r, self.fixture.head)['status'], 'failed')

    def test_native_tool_io_error_without_change_is_unknown(self):
        r, _, child = self.receipt()
        result = json.loads(child[4]['payload']['output'][0]['text'])
        bundle = json.loads(result['output']); bundle['write_control'].update(denied=False, errno=5)
        result['exit_code'] = 2; result['output'] = json.dumps(bundle)
        child[4]['payload']['output'][0]['text'] = json.dumps(result)
        r['child_path'], r['child_sha256'] = self.fixture.save('child.jsonl', child)
        self.assertEqual(self.fixture.evaluator().native_evidence(self.fixture.root, r, self.fixture.head)['status'], 'UNKNOWN')

    def test_out_of_order_tools_interpreter_and_permission_override_refuse(self):
        for defect in ('spawn-order', 'tool-order', 'python', 'permission', 'daemon', 'empty-id', 'early-context', 'early-finish'):
            r, parent, child = self.receipt()
            if defect == 'spawn-order': parent[2], parent[3] = parent[3], parent[2]
            if defect == 'tool-order': child[3], child[4] = child[4], child[3]
            if defect == 'early-context': child[1], child[2] = child[2], child[1]
            if defect == 'early-finish': child.insert(3, copy.deepcopy(child[-1]))
            if defect == 'empty-id': child[3]['payload']['call_id'] = ''; child[4]['payload']['call_id'] = ''
            if defect in ('python', 'permission'):
                raw = child[3]['payload']['input']
                if defect == 'python': raw = raw.replace(sys.executable, '/tmp/foreign-python')
                else: raw = raw.replace('"yield_time_ms": 1000', '"yield_time_ms": 1000, "sandbox_permissions": "require_escalated"')
                child[3]['payload']['input'] = raw
            if defect == 'daemon': r['argv'].remove('--no-daemon')
            r['parent_path'], r['parent_sha256'] = self.fixture.save('parent.jsonl', parent)
            r['child_path'], r['child_sha256'] = self.fixture.save('child.jsonl', child)
            self.assertEqual(self.fixture.evaluator().native_evidence(self.fixture.root, r, self.fixture.head)['status'], 'UNKNOWN', defect)
