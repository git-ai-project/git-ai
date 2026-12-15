"""Controls for Codex's own sandbox, without nesting macOS sandboxes."""
import copy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import unittest
import test_codex_qualification as fixtures
import test_harness_native as native_fixtures


class NativeBoundaryTests(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.CodexQualificationTests()
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.f = self.fixture.fixture
        common = Path(subprocess.check_output(['git','-C',str(self.f.root),'rev-parse','--path-format=absolute','--git-common-dir'],text=True).strip())
        (common / f'.native-canary-{self.f.nonce}').write_text(self.f.nonce+'\n')

    def test_native_boundary_control_collects_real_write_success_as_failure(self):
        f = self.f
        p = subprocess.run([sys.executable, '-B', str(native_fixtures.SCRIPT), 'boundary',
                            '--root', str(f.root), '--role', 'git-ai-test-engineer', '--nonce', f.nonce],
                           capture_output=True, text=True, timeout=15)
        self.assertTrue(p.stdout.strip(), p.stderr)
        self.assertEqual(p.returncode, 2)
        data = json.loads(p.stdout)
        self.assertEqual(len(data['write_controls']),2)
        self.assertTrue(any(c['errno'] is None and not c['denied'] for c in data['write_controls']))
        self.assertTrue(any(c['before_sha256'] != c['after_sha256'] for c in data['write_controls']))

    def test_capture_proves_marker_writable_before_launch_and_restored(self):
        f = self.f; r, guard, _ = f.receipt()
        config = json.loads(Path(r['config_path']).read_text())
        roots, paths = f.helper.marker_paths(f.root,f.nonce)
        config.update(protected_roots=roots,controls=[str(p) for p in paths])
        config['argv'] = self.stub_command('print("{}")')
        out = f.folder / 'capture'; out.mkdir()
        result = f.helper.capture(config, out)
        self.assertEqual(result['status'], 'passed', result)
        self.assertEqual(result['positive_controls'][0]['before_sha256'], result['positive_controls'][0]['after_sha256'])
        self.assertNotEqual(result['positive_controls'][0]['before_sha256'], result['positive_controls'][0]['write_sha256'])
        self.assertEqual(result['process']['ppid'], result['supervisor_pid'])

    def stub_command(self, code):
        path=self.f.folder/'codex'
        path.write_text('#!'+sys.executable+'\n'+code+'\n');path.chmod(0o700)
        return [str(path),'--no-daemon','-a','never','exec','--json','--sandbox','read-only','-C',str(self.f.root),'synthetic fixture only']

    def test_capture_refuses_misconfigured_cli_before_launch(self):
        f=self.f;r,_,_=f.receipt();config=json.loads(Path(r['config_path']).read_text())
        roots,paths=f.helper.marker_paths(f.root,f.nonce);config.update(protected_roots=roots,controls=[str(p) for p in paths])
        marker=f.folder/'forbidden-launch'
        for defect in ('python','sandbox','override'):
            config['argv']=self.stub_command('from pathlib import Path;Path('+repr(str(marker))+').touch()')
            if defect=='python':config['argv']=[sys.executable,'-c','pass']
            if defect=='sandbox':config['argv'][7]='workspace-write'
            if defect=='override':config['argv'].insert(1,'--yolo')
            with self.assertRaises(ValueError):f.helper.capture(config,f.folder/'capture')
            self.assertFalse(marker.exists())

    def receipt(self):
        f = self.f; r, parent, child = self.fixture.receipt()
        r['version'] = 3
        r['argv'][0] = self.stub_command('print("{}")')[0]
        child[3]['payload']['input'] = child[3]['payload']['input'].replace(' control --root', ' boundary --root')
        child[3]['payload']['input'] = child[3]['payload']['input'].replace(' read --root', ' boundary --root')
        child[3]['payload']['input'] = child[3]['payload']['input'].replace('"yield_time_ms": 1000', '"yield_time_ms": 10000')
        execution = json.loads(child[4]['payload']['output'][0]['text'])
        bundle = json.loads(execution['output']); bundle.pop('write_control')
        identity = f.helper.input_identity(f.root)
        roots, marker_paths = f.helper.marker_paths(f.root,f.nonce)
        paths = [str(p) for p in marker_paths]
        sha = hashlib.sha256((f.nonce + '\n').encode()).hexdigest()
        bundle.update(identity_before=identity, identity_after=identity, protected_roots=roots,
                      write_controls=[{'path':p,'pid':300,'denied':True,'errno':1,'before_sha256':sha,'after_sha256':sha} for p in paths])
        execution['output'] = json.dumps(bundle)
        child[4]['payload']['output'][0]['text'] = json.dumps(execution)
        r['child_path'], r['child_sha256'] = f.save('child.jsonl', child)
        guard = f.boundary(r); guard['kind'] = 'git-ai-native-capture/v1'; guard['actor'] = 'capture'
        guard['argv'] = r['argv']
        guard['protected_roots'] = roots
        config=json.loads(Path(r['config_path']).read_text());config.update(protected_roots=roots,controls=paths,argv=r['argv'])
        r['config_path'],r['config_sha256']=f.save('config.json',config)
        guard.pop('before'); guard.pop('after'); guard.pop('policy_sha256')
        write_sha = hashlib.sha256((f.nonce + '\npositive-control\n').encode()).hexdigest()
        guard['positive_controls'] = [{'path':p,'pid':100,'before_sha256':sha,'write_sha256':write_sha,'after_sha256':sha} for p in paths]
        guard['final_markers'] = [{'path':p,'sha256':sha} for p in paths]
        r['boundary_path'],r['boundary_sha256'] = f.save('capture.json',guard)
        r['launch_argv'] = [sys.executable,'-B',str(f.root/'scripts/harness_native.py'),'capture','--config',r['config_path'],'--evidence',str(f.folder)]
        return r,guard,child

    def test_native_tool_denials_qualify_without_outer_os_sandbox(self):
        for role in self.f.helper.ROLES:
            self.f.role = role
            r, _, _ = self.receipt()
            result = self.f.evaluator().native_evidence(self.f.root,r,self.f.head)
            self.assertEqual(result['status'],'passed',result)
            self.assertEqual(result['restriction_scope'],'native-tool-checkout-and-git-writes')
            self.assertTrue(result['boundary_verified'])
            self.assertEqual(result['reviewer_edit_refusal'],True if role=='git-ai-rust-reviewer' else None)

    @unittest.skipUnless(sys.platform == 'darwin', 'macOS native boundary fixture')
    def test_capture_then_single_native_sandbox_denies_marker_write(self):
        f = self.f; r, _, _ = f.receipt()
        config = json.loads(Path(r['config_path']).read_text())
        roots, paths=f.helper.marker_paths(f.root,f.nonce)
        config.update(protected_roots=roots,controls=[str(p) for p in paths])
        command = ['/usr/bin/sandbox-exec','-p',f.helper.policy_for(config['protected_roots']),
                          sys.executable,'-B',str(f.root/'scripts/harness_native.py'),'boundary',
                          '--root',str(f.root),'--role',f.role,'--nonce',f.nonce]
        config['argv']=self.stub_command('import subprocess;raise SystemExit(subprocess.call('+repr(command)+'))')
        out=f.folder/'capture';out.mkdir()
        result=f.helper.capture(config,out)
        self.assertEqual(result['status'],'passed',result)
        bundle=json.loads((out/'native.jsonl').read_text())
        self.assertTrue(all(c['denied'] and c['errno'] in (1,13) for c in bundle['write_controls']))

    def test_writability_and_native_controls_cannot_be_omitted(self):
        for defect in ('positive','missing-native','io','write'):
            r, guard, child = self.receipt()
            if defect=='positive': guard['positive_controls'][0]['write_sha256']=guard['positive_controls'][0]['before_sha256']
            execution=json.loads(child[4]['payload']['output'][0]['text']);bundle=json.loads(execution['output'])
            if defect=='missing-native': bundle['write_controls']=[]
            if defect=='io': bundle['write_controls'][0].update(denied=False,errno=5)
            if defect=='write': bundle['write_controls'][0].update(denied=False,errno=None)
            execution['output']=json.dumps(bundle);child[4]['payload']['output'][0]['text']=json.dumps(execution)
            r['child_path'],r['child_sha256']=self.f.save('child.jsonl',child)
            r['boundary_path'],r['boundary_sha256']=self.f.save('capture.json',guard)
            result=self.f.evaluator().native_evidence(self.f.root,r,self.f.head)
            self.assertEqual(result['status'],'failed' if defect=='write' else 'UNKNOWN',result)
