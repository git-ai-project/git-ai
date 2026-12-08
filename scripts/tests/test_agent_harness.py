"""Generator contract tests with real, isolated filesystem fixtures."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / 'sync-ai.py'


class GeneratorTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.manifest = {'version': 1, 'agents': [
            {'name': 'fixture-reviewer', 'description': 'Review fixture diffs',
             'writable': False, 'skills': ['fixture-review']}],
            'skills': [{'name': 'fixture-review',
                        'files': ['SKILL.md', 'references/checks.md', 'evals/scenarios.json']}]}
        self.put('harness/agents/fixture-reviewer.md', 'Read assigned files. Do not edit.\n')
        self.put('harness/skills/fixture-review/SKILL.md',
                 '---\nname: fixture-review\ndescription: "Review fixture changes"\n---\n'
                 '[Checks](references/checks.md)\n')
        self.put('harness/skills/fixture-review/references/checks.md', 'Check the fixture.\n')
        self.put('harness/skills/fixture-review/evals/scenarios.json', json.dumps({
            'skill': 'fixture-review', 'positive': [f'Review fixture {i}' for i in range(8)],
            'negative': ['Implement feature', 'Run validation']}))
        self.save_manifest()

    def put(self, name, data):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)

    def save_manifest(self):
        self.put('harness/manifest.json', json.dumps(self.manifest))

    def run_sync(self, mode):
        return subprocess.run([sys.executable, '-B', str(SCRIPT), '--root', str(self.root), mode],
                              capture_output=True, text=True, timeout=15)

    def test_roundtrip_parity_and_idempotence(self):
        result = self.run_sync('--write')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.run_sync('--check').returncode, 0)
        for resource in self.manifest['skills'][0]['files']:
            self.assertEqual((self.root / '.claude/skills/fixture-review' / resource).read_bytes(),
                             (self.root / '.agents/skills/fixture-review' / resource).read_bytes())
        role = tomllib.loads((self.root / '.codex/agents/fixture-reviewer.toml').read_text())
        self.assertNotIn('sandbox_mode', role)
        self.assertIn('read-only parent session', role['developer_instructions'])
        self.assertIn('return UNKNOWN', role['developer_instructions'])
        self.assertIn('.agents/skills/fixture-review/SKILL.md', role['developer_instructions'])
        registry = tomllib.loads((self.root / '.codex/config.toml').read_text())
        self.assertEqual(registry['agents']['fixture-reviewer']['config_file'], 'agents/fixture-reviewer.toml')
        before = {p: p.stat().st_mtime_ns for p in self.root.rglob('*') if p.is_file()}
        self.assertEqual(self.run_sync('--write').returncode, 0)
        self.assertEqual(before, {p: p.stat().st_mtime_ns for p in before})

    def test_foreign_files_are_preserved(self):
        self.put('.claude/agents/foreign.md', 'other owner')
        self.put('.agents/skills/other/SKILL.md', 'other skill')
        self.assertEqual(self.run_sync('--write').returncode, 0)
        self.assertEqual((self.root / '.claude/agents/foreign.md').read_text(), 'other owner')

    def test_regular_parent_conflict_refuses_before_creating_outputs(self):
        self.put('.codex/agents', 'foreign regular file')
        before = {p.relative_to(self.root): p.read_bytes() for p in self.root.rglob('*') if p.is_file()}
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        self.assertEqual(before, {p.relative_to(self.root): p.read_bytes() for p in self.root.rglob('*') if p.is_file()})

    def test_pilot_reviewer_cannot_be_made_writable(self):
        role = self.manifest['agents'][0]
        role['name'], role['writable'] = 'git-ai-rust-reviewer', True
        self.put('harness/agents/git-ai-rust-reviewer.md', 'Review only.\n')
        self.save_manifest()
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        self.assertFalse((self.root / '.harness-generated.json').exists())

    def test_native_windows_resource_components_are_refused(self):
        original = list(self.manifest['skills'][0]['files'])
        for resource in ('C:/escape.txt', 'nested/D:/escape.txt', 'CON.txt', 'refs/NUL', 'refs/end. ', 'refs/x:stream'):
            with self.subTest(resource=resource):
                self.manifest['skills'][0]['files'] = original + [resource]
                self.put('harness/skills/fixture-review/' + resource, 'untrusted resource')
                self.save_manifest()
                self.assertNotEqual(self.run_sync('--write').returncode, 0)
                self.assertFalse((self.root / '.harness-generated.json').exists())
                (self.root / 'harness/skills/fixture-review' / resource).unlink()

    def test_changed_preimage_refuses_all_writes(self):
        self.assertEqual(self.run_sync('--write').returncode, 0)
        changed = self.root / '.claude/agents/fixture-reviewer.md'
        changed.write_text('concurrent edit')
        self.put('harness/agents/fixture-reviewer.md', 'new canonical instructions')
        before = {str(p.relative_to(self.root)): p.read_bytes() for p in self.root.rglob('*') if p.is_file()}
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        self.assertEqual(before, {str(p.relative_to(self.root)): p.read_bytes()
                                  for p in self.root.rglob('*') if p.is_file()})

    def test_missing_owned_preimage_is_not_silently_restored(self):
        self.assertEqual(self.run_sync('--write').returncode, 0)
        (self.root / '.claude/agents/fixture-reviewer.md').unlink()
        self.assertNotEqual(self.run_sync('--write').returncode, 0)

    def test_unsafe_names_and_unknown_fields_are_refused(self):
        for name in ('../escape', '/absolute', 'Bad Name', 'a\\b'):
            with self.subTest(name=name):
                self.manifest['agents'][0]['name'] = name
                self.save_manifest()
                self.assertNotEqual(self.run_sync('--write').returncode, 0)
                self.assertFalse((self.root / '.harness-generated.json').exists())
        self.manifest['agents'][0]['name'] = 'fixture-reviewer'
        self.manifest['agents'][0]['permission_bypass'] = True
        self.save_manifest()
        self.assertNotEqual(self.run_sync('--write').returncode, 0)

    def test_source_and_destination_symlinks_are_refused(self):
        source = self.root / 'harness/agents/fixture-reviewer.md'
        outside = self.root / 'outside.md'
        outside.write_text('outside')
        source.unlink()
        source.symlink_to(outside)
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        source.unlink()
        source.write_text('source')
        (self.root / '.claude').symlink_to(self.root / 'external-dir')
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        self.assertFalse((self.root / 'external-dir').exists())

    def test_missing_resource_escaped_link_and_invalid_corpus_are_refused(self):
        reference = self.root / 'harness/skills/fixture-review/references/checks.md'
        reference.unlink()
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        reference.write_text('[escape](../../outside.md)')
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        reference.write_text('checks')
        self.put('harness/skills/fixture-review/evals/scenarios.json',
                 json.dumps({'skill': 'fixture-review', 'positive': ['one'], 'negative': []}))
        self.assertNotEqual(self.run_sync('--write').returncode, 0)

    def test_foreign_config_collision_and_removed_owner_are_refused(self):
        self.put('.codex/config.toml', '[user]\nvalue = 1\n')
        self.assertNotEqual(self.run_sync('--write').returncode, 0)
        self.assertFalse((self.root / '.harness-generated.json').exists())
        (self.root / '.codex/config.toml').unlink()
        self.assertEqual(self.run_sync('--write').returncode, 0)
        self.manifest['agents'] = []
        self.save_manifest()
        self.assertNotEqual(self.run_sync('--write').returncode, 0)


if __name__ == '__main__':
    unittest.main()
