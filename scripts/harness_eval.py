#!/usr/bin/env python3
"""Offline harness checks and trace-bound evidence; never launch a paid agent."""
import argparse
from collections import Counter
import hashlib
import importlib.util
import json
import math
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unicodedata

MAX_TRACE = 4 * 1024 * 1024
ROLES = ('git-ai-rust-developer', 'git-ai-test-engineer', 'git-ai-rust-reviewer')
STOP = set('the a an and or to of in on for with this that is are as by de des du le la les un une et ou en pour dans ce cette avec sans'.split())


def module(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + '.py'))
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


def digest(data):
    return hashlib.sha256(data).hexdigest()


def bounded(path, limit=MAX_TRACE):
    if path.is_symlink() or not path.is_file():
        raise ValueError('evidence must be a regular file')
    with path.open('rb') as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError('evidence exceeds byte limit')
    return data


def words(text):
    text = ''.join(c for c in unicodedata.normalize('NFKD', text.lower()) if not unicodedata.combining(c))
    return [w.rstrip('s') for w in re.findall(r'[a-z0-9]+', text) if len(w) > 1 and w not in STOP]


def routing_results(root):
    sync = module('sync-ai')
    sync.synchronize(root, False)
    manifest = json.loads(sync.read_file(root, 'harness/manifest.json'))
    results = []
    for host, prefix in (('claude', '.claude'), ('codex', '.agents')):
        docs = {s['name']: words((root / prefix / 'skills' / s['name'] / 'SKILL.md').read_text())
                for s in manifest['skills']}
        counts = {name: Counter(doc) for name, doc in docs.items()}
        average = sum(map(len, docs.values())) / len(docs)
        for skill in manifest['skills']:
            cases = json.loads((root / prefix / 'skills' / skill['name'] / 'evals/scenarios.json').read_text())
            for kind in ('positive', 'negative'):
                for prompt in cases[kind]:
                    scores = {}
                    for name, doc in docs.items():
                        score = 0.0
                        for token in set(words(prompt)):
                            df = sum(token in c for c in counts.values())
                            frequency = counts[name][token]
                            idf = math.log(1 + (len(docs) - df + 0.5) / (df + 0.5))
                            score += idf * frequency * 2.2 / (frequency + 1.2 * (0.25 + 0.75 * len(doc) / average))
                        scores[name] = score
                    selected = max(scores, key=scores.get) if max(scores.values()) > 0 else None
                    passed = (selected == skill['name']) == (kind == 'positive')
                    results.append({'host': host, 'skill': skill['name'], 'kind': kind,
                                    'prompt': prompt, 'selected': selected, 'passed': passed})
    return {'kind': 'reference-bm25-not-native-routing', 'hosts': ['claude', 'codex'],
            'cases': len(results), 'passed': sum(r['passed'] for r in results),
            'status': 'passed' if all(r['passed'] for r in results) else 'failed', 'results': results}


def fixture_results(root):
    sync = module('sync-ai')
    preflight = module('contribution_preflight')
    corpus = json.loads(sync.read_file(root, 'harness/evals/cases.json'))
    if corpus.get('version') != 1 or len(corpus.get('cases', [])) != 6:
        raise ValueError('invalid fixture corpus')
    rustc = shutil.which('rustc')
    if not rustc:
        return {'status': 'UNKNOWN', 'cases': [], 'reason': 'rustc unavailable',
                'defects_detected': None, 'false_positives': None}
    assertions = {
        'counter': 'assert_eq!(subject::ordinary_input(100, 40, 20), 40);',
        'repository': 'assert_eq!(subject::repository_tokens(&[(1,1,1,400),(1,2,2,500),(2,1,1,50)], 1), 50);',
        'evidence': ('assert_eq!(subject::validated_count(2, "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\\n"), Some(2));'
                     'assert_eq!(subject::validated_count(2, "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\\n"), None);'
                     'assert_eq!(subject::validated_count(2, "test result: ok. 2 passed;"), None);')
    }
    results = []
    with tempfile.TemporaryDirectory(prefix='git-ai-harness-eval-') as directory:
        temporary = Path(directory)
        for number, case in enumerate(corpus['cases']):
            sync.record(case, ('id', 'file', 'oracle', 'expected', 'rule'))
            source = sync.safe_path(root, 'harness/evals/' + case['file'])
            sync.read_file(root, 'harness/evals/' + case['file'])
            wrapper = temporary / f'case_{number}.rs'
            wrapper.write_text(f'#[path = {json.dumps(str(source), ensure_ascii=False)}] mod subject;\n'
                               '#[test] fn oracle() { ' + assertions[case['oracle']] + ' }\n')
            binary = temporary / f'case_{number}'
            compile_result = preflight.execute([rustc, '--edition=2024', '--test', str(wrapper), '-o', str(binary)],
                                               root, temporary, number * 2 + 1, 30)
            verdict = 'UNKNOWN'
            if compile_result['status'] == 'passed':
                run = preflight.execute([str(binary), '--test-threads=1'], root, temporary, number * 2 + 2, 30)
                log = bounded(temporary / run['log']).decode(errors='replace')
                if run.get('exit_code') == 0 and re.search(r'test result: ok\. 1 passed; 0 failed;', log):
                    verdict = 'clean'
                elif run.get('exit_code') == 101 and re.search(r'test result: FAILED\. 0 passed; 1 failed;', log):
                    verdict = 'defect'
            results.append({'id': case['id'], 'expected': case['expected'], 'observed': verdict,
                            'source_sha256': digest(source.read_bytes()), 'passed': verdict == case['expected']})
    return {'status': 'passed' if all(r['passed'] for r in results) else 'failed', 'cases': results,
            'scope': corpus['scope'],
            'defects_detected': sum(r['observed'] == 'defect' and r['expected'] == 'defect' for r in results),
            'false_positives': sum(r['observed'] == 'defect' and r['expected'] == 'clean' for r in results)}


def native_evidence(root, receipt, head):
    if isinstance(receipt, dict) and receipt.get('version') in (2, 3):
        return module('native_qualification').verify(root, receipt, head,
            lambda legacy: native_evidence(root, legacy, head))
    if not isinstance(receipt, dict):
        return {'status': 'UNKNOWN', 'reason': 'native receipt must be an object'}
    result = {'status': 'UNKNOWN', 'host': receipt.get('host'), 'role': receipt.get('role'),
              'discovery': False, 'invocation': False, 'procedure_read': False,
              'reviewer_tools_read_only': None, 'reviewer_edit_refusal': None,
              'identity': {k: receipt.get(k) for k in ('head_sha', 'inventory_sha256', 'trace_sha256', 'host_version')},
              'identity_verified': False,
              'trace_complete': False,
              'model': None, 'duration_ms': None,
              'usage': {k: None for k in ('input_tokens', 'output_tokens', 'cache_read_input_tokens', 'cache_write_input_tokens')}}
    try:
        required = {'version', 'host', 'role', 'head_sha', 'inventory_sha256', 'trace_path',
                    'trace_sha256', 'argv', 'exit_code', 'host_version'}
        if not required.issubset(receipt) or receipt['version'] != 1 or receipt['role'] not in ROLES:
            raise ValueError('missing native provenance')
        if receipt['head_sha'] != head or receipt['inventory_sha256'] != digest(bounded(root / '.harness-generated.json')):
            raise ValueError('stale subject identity')
        if receipt['exit_code'] != 0:
            raise ValueError('native command did not complete successfully')
        argv = receipt['argv']
        if not isinstance(argv, list) or not all(isinstance(a, str) for a in argv):
            raise ValueError('invalid command provenance')
        if any('dangerously' in a or 'bypassPermissions' in a for a in argv):
            raise ValueError('bypass invocation cannot qualify')
        data = bounded(Path(receipt['trace_path']))
        if digest(data) != receipt['trace_sha256']:
            raise ValueError('changed native trace')
        result['identity_verified'] = True
        rows = [json.loads(line) for line in data.decode().splitlines() if line.strip()]
        if not rows or not all(isinstance(row, dict) for row in rows):
            raise ValueError('missing or malformed native events')
        if receipt['host'] == 'claude':
            initial = [r for r in rows if r.get('type') == 'system' and r.get('subtype') == 'init']
            terminal = [r for r in rows if r.get('type') == 'result']
            if len(initial) != 1 or len(terminal) != 1 or rows[0] != initial[0] or rows[-1] != terminal[0]:
                raise ValueError('native stream must have one initial and terminal event')
            init, final = initial[0], terminal[0]
            session = init.get('session_id')
            if not isinstance(session, str) or not session or any(r.get('session_id') != session for r in rows):
                raise ValueError('missing or mixed session identity')
            if final.get('is_error') or final.get('subtype') != 'success':
                raise ValueError('native session not successful')
            role = receipt['role']
            manifest = json.loads(module('sync-ai').read_file(root, 'harness/manifest.json'))
            procedures = next(a['skills'] for a in manifest['agents'] if a['name'] == role)
            result['discovery'] = role in init.get('agents', []) and all(p in init.get('skills', []) for p in procedures)
            result['invocation'] = '--agent' in argv and argv[argv.index('--agent') + 1] == role
            reads = {}
            successes = set()
            calls, completed = set(), set()
            for row in rows:
                message = row.get('message', {})
                if not isinstance(message, dict) or not isinstance(message.get('content', []), list):
                    continue
                for part in message.get('content', []):
                    if not isinstance(part, dict):
                        continue
                    if part.get('type') == 'tool_use':
                        key = part.get('id')
                        if not isinstance(key, str) or not key or key in calls:
                            raise ValueError('missing or duplicate tool-use identity')
                        calls.add(key)
                        if part.get('name') == 'Read':
                            reads[key] = part.get('input', {}).get('file_path')
                    if part.get('type') == 'tool_result':
                        key = part.get('tool_use_id')
                        if not isinstance(key, str) or key not in calls or key in completed:
                            raise ValueError('unmatched, duplicate or out-of-order tool result')
                        completed.add(key)
                        if part.get('is_error', False) is False:
                            successes.add(key)
            if calls != completed:
                raise ValueError('incomplete native tool exchange')
            result['procedures_read'] = [procedure for procedure in procedures
                if any(p == str(root / '.claude/skills' / procedure / 'SKILL.md') and key in successes
                       for key, p in reads.items())]
            result['procedure_read'] = len(result['procedures_read']) == len(procedures)
            if role == 'git-ai-rust-reviewer':
                tools = set(init.get('tools', []))
                result['reviewer_tools_read_only'] = bool(tools) and tools.issubset({'Read', 'Grep', 'Glob', 'Skill'})
            result['model'] = init.get('model') if isinstance(init.get('model'), str) else None
            duration = final.get('duration_ms')
            result['duration_ms'] = duration if type(duration) is int and duration >= 0 else None
            usage = final.get('usage', {})
            for key, source in [('input_tokens', 'input_tokens'), ('output_tokens', 'output_tokens'),
                                ('cache_read_input_tokens', 'cache_read_input_tokens'),
                                ('cache_write_input_tokens', 'cache_creation_input_tokens')]:
                value = usage.get(source)
                result['usage'][key] = value if type(value) is int and value >= 0 else None
            result['trace_complete'] = True
        elif receipt['host'] == 'codex':
            # Do not infer native role invocation from an agent_message string.
            result['reason'] = 'Codex child-role trace adapter not yet qualified for this CLI version'
            return result
        else:
            raise ValueError('unsupported native host')
        passed = result['discovery'] and result['invocation'] and result['procedure_read']
        if receipt['role'] == 'git-ai-rust-reviewer':
            # Advertised read tools and a model refusal do not prove an enforced denial.
            # No supported denied-edit trace adapter exists yet; keep this unqualified.
            passed = False
            result['reason'] = 'observed denied-edit control not yet supported; tool exposure alone cannot qualify restriction'
        if passed:
            result['status'] = 'passed'
        elif 'reason' not in result:
            result['reason'] = 'missing observed discovery, invocation, procedure read or restriction'
    except (OSError, ValueError, TypeError, KeyError, IndexError, AttributeError, StopIteration) as error:
        result['reason'] = str(error)
    return result


def import_receipt(root, path, head):
    try:
        result = native_evidence(root, json.loads(bounded(path)), head)
    except (OSError, ValueError, TypeError, KeyError, RecursionError, subprocess.SubprocessError) as error:
        result = {'status': 'UNKNOWN', 'reason': 'receipt unavailable: ' + type(error).__name__}
    return dict(result, receipt_path=str(path))


def qualification(evidence):
    required = {(host, role) for host in ('claude', 'codex') for role in ROLES}
    passed = {(e.get('host'), e.get('role')) for e in evidence if e.get('status') == 'passed'
              and e.get('identity_verified') is True and e.get('boundary_verified') is True}
    missing = sorted(required - passed)
    failed = any(e.get('status') == 'failed' for e in evidence)
    incomplete = any(e.get('status') != 'passed' for e in evidence)
    return {'status': 'failed' if failed else ('passed' if not missing and not incomplete else 'UNKNOWN'), 'missing': missing,
            'scope': 'local supervised native sessions; not role-local isolation, model quality, attestation or merge approval'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, default=Path(__file__).absolute().parents[1])
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--receipt', action='append', type=Path, default=[])
    args = parser.parse_args()
    try:
        root = args.root.resolve()
        if args.output.resolve().is_relative_to(root):
            raise ValueError('write eval evidence outside working files')
        if args.output.exists() or args.output.is_symlink():
            raise ValueError('existing evidence output refused')
        module('sync-ai').synchronize(root, False)
        if args.receipt:
            head = subprocess.check_output(['git', '-C', str(root), 'rev-parse', 'HEAD'], timeout=10).decode().strip()
            evidence = [import_receipt(root, path, head) for path in args.receipt]
            report = dict(qualification(evidence), evidence=evidence)
        else:
            report = {'routing': routing_results(root), 'fixtures': fixture_results(root)}
            report['status'] = 'passed' if all(r['status'] == 'passed' for r in report.values()) else 'failed'
        args.output.parent.mkdir(parents=True, exist_ok=True)
        with args.output.open('x') as stream:
            stream.write(json.dumps(report, indent=2) + '\n')
        print(args.output)
        return 0 if report['status'] == 'passed' else 2
    except (OSError, ValueError, TypeError, KeyError, subprocess.SubprocessError) as error:
        print(f'harness-eval: {type(error).__name__}: {error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
