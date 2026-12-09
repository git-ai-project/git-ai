"""Behavior regressions for upstream review, using disposable Git/process fixtures."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

import test_agent_harness as generator_fixtures
import test_contribution_preflight as preflight_fixtures
import test_native_qualification as receipt_fixtures

ROOT = Path(__file__).resolve().parents[2]


class CampaignImportTests(unittest.TestCase):
    def test_unavailable_receipt_preserves_observed_control_failure(self):
        fixture = receipt_fixtures.QualificationTests()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        receipt, guard, _ = fixture.receipt()
        guard['status'] = 'failed'
        guard['before'][0].update(denied=False, errno=None)
        receipt['boundary_path'], receipt['boundary_sha256'] = fixture.save('boundary.json', guard)
        known = fixture.folder / 'receipt.json'
        known.write_text(json.dumps(receipt))
        self.assertEqual(fixture.evaluator().native_evidence(fixture.root, receipt, fixture.head)['status'], 'failed')
        for kind in ('missing', 'json', 'utf8', 'oversized'):
            bad = fixture.folder / ('bad-' + kind)
            if kind == 'json':
                bad.write_text('{')
            elif kind == 'utf8':
                bad.write_bytes(b'\xff')
            elif kind == 'oversized':
                with bad.open('wb') as stream:
                    stream.truncate(4 * 1024 * 1024 + 1)
            for reverse in (False, True):
                with self.subTest(kind=kind, reverse=reverse):
                    output = fixture.folder / f'result-{kind}-{reverse}.json'
                    receipts = [known, bad] if not reverse else [bad, known]
                    argv = [sys.executable, '-B', str(ROOT / 'scripts/harness_eval.py'),
                            '--root', str(fixture.root), '--output', str(output)]
                    for path in receipts:
                        argv.extend(['--receipt', str(path)])
                    result = subprocess.run(argv, env=fixture.env, capture_output=True, timeout=30)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertTrue(output.is_file(), result.stderr)
                    report = json.loads(output.read_text())
                    self.assertEqual(report['status'], 'failed')
                    self.assertEqual(len(report['evidence']), 2)
                    self.assertEqual(sorted(e['status'] for e in report['evidence']), ['UNKNOWN', 'failed'])
                    unavailable = next(e for e in report['evidence'] if e['status'] == 'UNKNOWN')
                    self.assertEqual(unavailable['receipt_path'], str(bad))

    def test_extra_unknown_receipt_prevents_complete_campaign_pass(self):
        module = receipt_fixtures.QualificationTests().evaluator()
        evidence = [{'host': host, 'role': role, 'status': 'passed',
                     'identity_verified': True, 'boundary_verified': True}
                    for host in ('claude', 'codex') for role in module.ROLES]
        self.assertEqual(module.qualification(evidence)['status'], 'passed')
        evidence.append({'status': 'UNKNOWN', 'receipt_path': 'unavailable'})
        self.assertEqual(module.qualification(evidence)['status'], 'UNKNOWN')
        evidence.append({'status': 'failed'})
        self.assertEqual(module.qualification(evidence)['status'], 'failed')


class CheckoutLineEndingTests(unittest.TestCase):
    def test_fresh_autocrlf_checkout_preserves_generated_byte_identity(self):
        fixture = generator_fixtures.GeneratorTests()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        self.assertEqual(fixture.run_sync('--write').returncode, 0)
        attributes = ROOT / '.gitattributes'
        if attributes.is_file():
            shutil.copyfile(attributes, fixture.root / '.gitattributes')
        env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1',
                   GIT_TRACE2_EVENT='0', GIT_TRACE2='0', GIT_TRACE2_PERF='0')
        for args in [('init', '-q'), ('config', 'user.name', 'Fixture'),
                     ('config', 'user.email', 'fixture@example.invalid'),
                     ('add', '--all'), ('commit', '-qm', 'fixture')]:
            subprocess.run(['git', '-C', str(fixture.root), *args], env=env,
                           capture_output=True, check=True)
        with tempfile.TemporaryDirectory() as directory:
            checkout = Path(directory) / 'checkout'
            subprocess.run(['git', '-c', 'core.autocrlf=true', 'clone', '--no-local',
                            str(fixture.root), str(checkout)], env=env, capture_output=True, check=True)
            subprocess.run(['git', '-C', str(checkout), 'config', 'core.autocrlf', 'true'],
                           env=env, check=True)
            status = subprocess.check_output(['git', '-C', str(checkout), 'status', '--porcelain'], env=env)
            self.assertEqual(status, b'')
            result = subprocess.run([sys.executable, '-B', str(generator_fixtures.SCRIPT),
                                     '--root', str(checkout), '--check'],
                                    env=env, capture_output=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stderr)
            for path in fixture.root.rglob('*'):
                if path.is_file() and '.git' not in path.relative_to(fixture.root).parts:
                    self.assertEqual(path.read_bytes(), (checkout / path.relative_to(fixture.root)).read_bytes())


class VerificationSelectionTests(unittest.TestCase):
    setUp = preflight_fixtures.PreflightTests.setUp
    git = preflight_fixtures.PreflightTests.git
    run_preflight = preflight_fixtures.PreflightTests.run_preflight
    report = preflight_fixtures.PreflightTests.report

    def test_verify_honors_explicit_scope_and_task_selection(self):
        result = self.run_preflight('--test-filter', 'usage_period')
        self.assertEqual(result.returncode, 0, result.stderr)
        path, _ = self.report(result)
        self.assertEqual(self.run_preflight('--verify', str(path), '--test-filter', 'usage_period').returncode, 0)
        for extra in [('--test-filter', 'rebase'), ('--task', str(self.root / 'missing-task'))]:
            with self.subTest(extra=extra):
                result = self.run_preflight('--verify', str(path), *extra)
                self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_verify_without_filter_displays_the_recorded_scope(self):
        for filters, scope in [(('usage_period',), '["usage_period"]'), ((), 'full suite')]:
            args = [item for value in filters for item in ('--test-filter', value)]
            path, _ = self.report(self.run_preflight(*args))
            result = self.run_preflight('--verify', str(path))
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('scope: ' + scope, result.stdout)

    def test_report_cannot_select_a_program_for_verification(self):
        path, report = self.report(self.run_preflight())
        marker = self.root / 'report-program-executed'
        program = self.root / 'report-task'
        program.write_text('#!' + sys.executable + '\nfrom pathlib import Path\n'
                           + f'Path({str(marker)!r}).touch()\nprint("fake Task")\n')
        program.chmod(0o700)
        report['task'] = str(program)
        path.write_text(json.dumps(report))
        result = self.run_preflight('--verify', str(path))
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(marker.exists(), 'verification must never execute a report-selected program')


class PrivateNativeCaptureTests(unittest.TestCase):
    @unittest.skipUnless(os.name == 'posix', 'native capture permissions require POSIX')
    def test_native_streams_are_private_under_permissive_umask(self):
        spec = importlib.util.spec_from_file_location('harness_native', ROOT / 'scripts/harness_native.py')
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            out, errors = root / 'native.jsonl', root / 'native.stderr'
            previous = os.umask(0o022)
            try:
                result = module.run_bounded([sys.executable, '-c',
                    'import sys;print("private fixture");print("diagnostic",file=sys.stderr)'],
                    root, out, stderr_path=errors)
            finally:
                os.umask(previous)
            self.assertEqual(result['status'], 'passed')
            self.assertEqual(out.read_text(), 'private fixture\n')
            self.assertEqual(errors.read_text(), 'diagnostic\n')
            self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(errors.stat().st_mode), 0o600)


if __name__ == '__main__':
    unittest.main()
