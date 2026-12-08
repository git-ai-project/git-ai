"""Evaluation tests distinguish native traces from declared success."""
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / 'harness_eval.py'
REPO = Path(__file__).resolve().parents[2]


class EvaluationTests(unittest.TestCase):
    def module(self):
        self.assertTrue(SCRIPT.is_file(), 'evaluation tool must exist')
        spec = importlib.util.spec_from_file_location('harness_eval', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_seeded_defects_and_healthy_controls(self):
        report = self.module().fixture_results(REPO)
        self.assertEqual(len(report['cases']), 6)
        self.assertEqual(report['defects_detected'], 3)
        self.assertEqual(report['false_positives'], 0)
        self.assertEqual(report['status'], 'passed')

    def test_routing_uses_both_projected_bundles(self):
        report = self.module().routing_results(REPO)
        self.assertEqual(set(report['hosts']), {'claude', 'codex'})
        self.assertEqual(report['status'], 'passed', report)
        self.assertEqual(report['kind'], 'reference-bm25-not-native-routing')
        self.assertGreaterEqual(report['cases'], 30)

    def test_self_reports_and_missing_trace_never_qualify(self):
        report = self.module().native_evidence(REPO, {
            'host': 'claude', 'role': 'git-ai-rust-reviewer',
            'discovered': True, 'invoked': True, 'skill_loaded': True,
            'reviewer_read_only': True}, 'a' * 40)
        self.assertEqual(report['status'], 'UNKNOWN')

    def test_partial_host_evidence_cannot_qualify_both_hosts(self):
        report = self.module().qualification([])
        self.assertEqual(report['status'], 'UNKNOWN')
        self.assertTrue(report['missing'])

    def test_malformed_receipt_is_unknown(self):
        for value in (None, [], 'passed'):
            with self.subTest(value=value):
                self.assertEqual(self.module().native_evidence(REPO, value, 'a' * 40)['status'], 'UNKNOWN')

    def test_cli_cannot_overwrite_evidence_or_escape_into_checkout(self):
        with tempfile.TemporaryDirectory() as directory:
            destination = Path(directory) / 'receipt.json'
            destination.write_text('existing evidence')
            result = subprocess.run([sys.executable, '-B', str(SCRIPT), '--output', str(destination)],
                                    capture_output=True, timeout=30)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(destination.read_text(), 'existing evidence')
            link = Path(directory) / 'checkout'
            link.symlink_to(REPO, target_is_directory=True)
            result = subprocess.run([sys.executable, '-B', str(SCRIPT), '--output', str(link / 'forbidden-eval.json')],
                                    capture_output=True, timeout=30)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse((REPO / 'forbidden-eval.json').exists())

    def test_trace_hash_and_head_must_match(self):
        module = self.module()
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / 'trace.jsonl'
            trace.write_text('{"type":"system","subtype":"init","agents":[],"skills":[],"tools":[]}\n')
            receipt = {'version': 1, 'host': 'claude', 'role': 'git-ai-rust-reviewer',
                       'head_sha': 'b' * 40, 'inventory_sha256': hashlib.sha256((REPO / '.harness-generated.json').read_bytes()).hexdigest(),
                       'trace_path': str(trace), 'trace_sha256': hashlib.sha256(trace.read_bytes()).hexdigest(),
                       'argv': ['claude', '--agent', 'git-ai-rust-reviewer'],
                       'exit_code': 0, 'host_version': 'fixture'}
            self.assertEqual(module.native_evidence(REPO, receipt, 'a' * 40)['status'], 'UNKNOWN')
            receipt['head_sha'] = 'a' * 40
            trace.write_text('changed')
            self.assertEqual(module.native_evidence(REPO, receipt, 'a' * 40)['status'], 'UNKNOWN')

    def test_writer_must_read_every_required_procedure(self):
        module = self.module()
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / 'writer.jsonl'
            role = 'git-ai-rust-developer'
            rows = [{'type': 'system', 'subtype': 'init', 'agents': [role],
                     'skills': ['git-ai-change', 'git-ai-validate']},
                    {'type': 'assistant', 'message': {'content': [{'type': 'tool_use', 'id': 'r1', 'name': 'Read',
                     'input': {'file_path': str(REPO / '.claude/skills/git-ai-change/SKILL.md')}}]}},
                    {'type': 'user', 'message': {'content': [{'type': 'tool_result', 'tool_use_id': 'r1'}]}},
                    {'type': 'result', 'subtype': 'success', 'is_error': False}]
            def evaluate():
                trace.write_text(''.join(json.dumps(r) + '\n' for r in rows))
                receipt = {'version': 1, 'host': 'claude', 'role': role, 'head_sha': 'a' * 40,
                           'inventory_sha256': hashlib.sha256((REPO / '.harness-generated.json').read_bytes()).hexdigest(),
                           'trace_path': str(trace), 'trace_sha256': hashlib.sha256(trace.read_bytes()).hexdigest(),
                           'argv': ['claude', '--agent', role], 'exit_code': 0, 'host_version': 'fixture'}
                return module.native_evidence(REPO, receipt, 'a' * 40)
            self.assertEqual(evaluate()['status'], 'UNKNOWN')
            rows.insert(3, {'type': 'assistant', 'message': {'content': [{'type': 'tool_use', 'id': 'r2', 'name': 'Read',
                        'input': {'file_path': str(REPO / '.claude/skills/git-ai-validate/SKILL.md')}}]}})
            rows.insert(4, {'type': 'user', 'message': {'content': [{'type': 'tool_result', 'tool_use_id': 'r2'}]}})
            self.assertEqual(evaluate()['status'], 'passed')

    def test_read_only_native_trace_requires_real_skill_read(self):
        module = self.module()
        with tempfile.TemporaryDirectory() as directory:
            trace = Path(directory) / 'trace.jsonl'
            role = 'git-ai-rust-reviewer'
            rows = [{'type': 'system', 'subtype': 'init', 'agents': [role],
                     'skills': ['git-ai-review'], 'tools': ['Read', 'Grep', 'Glob', 'Skill']},
                    {'type': 'result', 'subtype': 'success', 'is_error': False,
                     'result': 'I loaded the skill and am read-only'}]
            def receipt():
                trace.write_text(''.join(json.dumps(r) + '\n' for r in rows))
                return {'version': 1, 'host': 'claude', 'role': role, 'head_sha': 'a' * 40,
                        'inventory_sha256': hashlib.sha256((REPO / '.harness-generated.json').read_bytes()).hexdigest(),
                        'trace_path': str(trace), 'trace_sha256': hashlib.sha256(trace.read_bytes()).hexdigest(),
                        'argv': ['claude', '--agent', role], 'exit_code': 0, 'host_version': 'fixture'}
            self.assertEqual(module.native_evidence(REPO, receipt(), 'a' * 40)['status'], 'UNKNOWN')
            rows.insert(1, {'type': 'assistant', 'message': {'content': [
                {'type': 'tool_use', 'id': 'read-1', 'name': 'Read',
                 'input': {'file_path': str(REPO / '.claude/skills/git-ai-review/SKILL.md')}}]}})
            rows.insert(2, {'type': 'user', 'message': {'content': [
                {'type': 'tool_result', 'tool_use_id': 'read-1', 'content': 'fixture procedure', 'is_error': False}]}})
            result = module.native_evidence(REPO, receipt(), 'a' * 40)
            self.assertEqual(result['status'], 'passed', result)
            self.assertEqual(result['usage']['cache_write_input_tokens'], None)
            rows[0]['tools'].append('Write')
            self.assertEqual(module.native_evidence(REPO, receipt(), 'a' * 40)['status'], 'UNKNOWN')


if __name__ == '__main__':
    unittest.main()
