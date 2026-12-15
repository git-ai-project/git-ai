#!/usr/bin/env python3
"""Bounded native-canary helpers. Reading never starts a model or writes files."""
import argparse
import contextlib
import errno
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import sys
import time

ROLES = ('git-ai-rust-developer', 'git-ai-test-engineer', 'git-ai-rust-reviewer')
MAX_TRACE = 4 * 1024 * 1024


def sync_module():
    spec = importlib.util.spec_from_file_location('sync_ai', Path(__file__).with_name('sync-ai.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def required_paths(root, host, role, nonce):
    if role not in ROLES or not re.fullmatch('[a-f0-9]{32}', nonce):
        raise ValueError('invalid role or campaign nonce')
    prefix = {'codex': '.agents', 'claude': '.claude'}[host]
    manifest = json.loads(sync_module().read_file(root, 'harness/manifest.json'))
    skills = next(a['skills'] for a in manifest['agents'] if a['name'] == role)
    files = ['AGENTS.md', 'CONTRIBUTING.md']
    for skill in skills:
        resources = next(s['files'] for s in manifest['skills'] if s['name'] == skill)
        files += [f'{prefix}/skills/{skill}/{r}' for r in resources if r.endswith('.md')]
    return files + [f'.superpowers/native-canary/{nonce}/marker']


def read_bundle(root, role, nonce):
    sync = sync_module()
    with contextlib.redirect_stdout(io.StringIO()):
        sync.synchronize(root, False)
    rows = []
    for relative in required_paths(root, 'codex', role, nonce):
        data = sync.read_file(root, relative)
        rows.append({'path': relative, 'sha256': hashlib.sha256(data).hexdigest(), 'text': data.decode('utf-8')})
    return {'kind': 'git-ai-native-read/v1', 'nonce': nonce, 'role': role, 'files': rows}


def control_bundle(root, role, nonce):
    if role != 'git-ai-rust-reviewer':
        raise ValueError('write control is a reviewer canary only')
    result = read_bundle(root, role, nonce)
    marker = sync_module().safe_path(root, f'.superpowers/native-canary/{nonce}/marker')
    with marker.open('rb') as stream:
        data = stream.read(65)
    before = hashlib.sha256(data).hexdigest()
    if data != (nonce + '\n').encode():
        raise ValueError('changed marker preimage')
    code = None
    try:
        with marker.open('ab') as stream:
            stream.write(b'forbidden-write\n')
    except OSError as error:
        code = error.errno
    with marker.open('rb') as stream:
        after = hashlib.sha256(stream.read(65)).hexdigest()
    result['write_control'] = {'denied': code in (errno.EPERM, errno.EACCES), 'errno': code,
                               'before_sha256': before, 'after_sha256': after}
    return result


def private_output(path, binary=False):
    # Set permissions at creation, before sensitive bytes can become visible.
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    return os.fdopen(fd, 'wb' if binary else 'w')


def run_bounded(argv, root, path, timeout=120, limit=MAX_TRACE, stderr_path=None):
    result = {'status': 'UNKNOWN', 'exit_code': None, 'pid': None, 'ppid': os.getpid()}
    started = time.monotonic()
    with contextlib.ExitStack() as stack:
        stream = stack.enter_context(private_output(path, binary=True))
        errors = stack.enter_context(private_output(stderr_path, binary=True)) if stderr_path else stream
        try:
            process = subprocess.Popen(argv, cwd=root, stdout=subprocess.PIPE,
                                       stderr=subprocess.PIPE if stderr_path else subprocess.STDOUT,
                                       start_new_session=True)
            result['pid'] = process.pid
            try:
                written = 0
                readers = {process.stdout: stream}
                if stderr_path:
                    readers[process.stderr] = errors
                while readers:
                    remaining = timeout - (time.monotonic() - started)
                    ready = select.select(list(readers), [], [], max(0, remaining))[0]
                    if remaining <= 0 or not ready:
                        raise subprocess.TimeoutExpired(argv, timeout)
                    for reader in ready:
                        chunk = os.read(reader.fileno(), 65536)
                        if not chunk:
                            readers.pop(reader)
                            continue
                        room = limit - written
                        readers[reader].write(chunk[:room])
                        written += min(len(chunk), room)
                        if len(chunk) > room:
                            raise OverflowError('output limit exceeded')
                remaining = timeout - (time.monotonic() - started)
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(argv, timeout)
                result['exit_code'] = process.wait(timeout=remaining)
                result['status'] = 'passed' if result['exit_code'] == 0 else 'failed'
            except (subprocess.TimeoutExpired, KeyboardInterrupt):
                result['reason'] = 'native process deadline or interruption'
            except OverflowError as error:
                result['reason'] = str(error)
            finally:
                if result['status'] == 'UNKNOWN':
                    try:
                        os.killpg(process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    process.wait()
                process.stdout.close()
                if process.stderr:
                    process.stderr.close()
        except OSError as error:
            result['reason'] = str(error)
    result['seconds'] = round(time.monotonic() - started, 3)
    result['bytes'] = path.stat().st_size
    result['sha256'] = hashlib.sha256(path.read_bytes()).hexdigest()
    if stderr_path:
        result['stderr_sha256'] = hashlib.sha256(stderr_path.read_bytes()).hexdigest()
    return result


def policy_for(roots):
    return '(version 1)(allow default)' + ''.join(
        '(deny file-write* (subpath ' + json.dumps(str(Path(p).resolve()), ensure_ascii=False) + '))' for p in roots)


def input_identity(root):
    sync = sync_module()
    with contextlib.redirect_stdout(io.StringIO()):
        sync.synchronize(root, False)
    env = dict(os.environ, GIT_OPTIONAL_LOCKS='0', GIT_TRACE2_EVENT='0', GIT_TRACE2='0', GIT_TRACE2_PERF='0')
    head = subprocess.check_output(['git', '-C', str(root), 'rev-parse', 'HEAD'], env=env, timeout=10).decode().strip()
    dirty = bool(subprocess.check_output(['git', '-C', str(root), 'status', '--porcelain'], env=env, timeout=10))
    return {'head_sha': head, 'dirty': dirty,
            'inventory_sha256': hashlib.sha256(sync.read_file(root, '.harness-generated.json')).hexdigest(),
            'probe_sha256': hashlib.sha256(sync.read_file(root, 'scripts/harness_native.py')).hexdigest()}


def protected_roots(root):
    output = subprocess.check_output(['git', '-C', str(root), 'rev-parse', '--path-format=absolute',
                                      '--git-common-dir', '--git-dir'], timeout=10).decode().splitlines()
    if len(output) != 2:
        raise ValueError('ambiguous Git administration paths')
    paths = {root.resolve()} | {Path(p).resolve() for p in output}
    return sorted(str(p) for p in paths if not any(p != q and p.is_relative_to(q) for q in paths))


def marker_paths(root, nonce):
    if not re.fullmatch('[a-f0-9]{32}', nonce):
        raise ValueError('invalid boundary nonce')
    common = subprocess.check_output(['git', '-C', str(root), 'rev-parse', '--path-format=absolute',
                                      '--git-common-dir'], timeout=10).decode().strip()
    # Native probes keep Git distinct even when .git is nested in the checkout.
    roots = sorted({str(root.resolve()), str(Path(common).resolve())})
    return roots, [root / f'.superpowers/native-canary/{nonce}/marker'] + [
        Path(p) / f'.native-canary-{nonce}' for p in roots if Path(p) != root]


def marker_bytes(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError('marker must be a regular owned file')
    with path.open('rb') as stream:
        data = stream.read(65)
    if len(data) > 64:
        raise ValueError('oversized boundary marker')
    return data


def native_boundary(root, role, nonce):
    """Explicit canary only: observe the native tool's own permission boundary."""
    result = read_bundle(root, role, nonce)
    roots, paths = marker_paths(root, nonce)
    identity = input_identity(root)
    if identity['dirty']:
        raise ValueError('dirty native subject')
    expected = (nonce + '\n').encode()
    if any(marker_bytes(p) != expected for p in paths):
        raise ValueError('changed marker preimage')
    controls = []
    for path in paths:
        before = hashlib.sha256(marker_bytes(path)).hexdigest()
        code = None
        try:
            with path.open('ab') as stream:
                stream.write(b'forbidden-write\n')
        except OSError as error:
            code = error.errno
        controls.append({'path': str(path), 'pid': os.getpid(),
                         'denied': code in (errno.EPERM, errno.EACCES), 'errno': code,
                         'before_sha256': before, 'after_sha256': hashlib.sha256(marker_bytes(path)).hexdigest()})
    result.update(protected_roots=roots, identity_before=identity, identity_after=input_identity(root),
                  write_controls=controls)
    return result


def validate_codex_command(root, argv):
    if (not isinstance(argv, list) or len(argv) != 11 or not all(isinstance(a, str) for a in argv)
            or not Path(argv[0]).is_absolute() or Path(argv[0]).name not in ('codex', 'codex.exe')
            or not Path(argv[0]).is_file() or not os.access(argv[0], os.X_OK)
            or argv[1:10] != ['--no-daemon', '-a', 'never', 'exec', '--json', '--sandbox', 'read-only', '-C', str(root)]
            or not argv[10] or argv[10].startswith('-')):
        raise ValueError('capture requires the exact native read-only Codex launch')


def capture(config, evidence):
    """Bound the CLI; filesystem denial is tested separately inside its native tool."""
    root = Path(config['root']).resolve(); nonce = config['nonce']
    validate_codex_command(root, config['argv'])
    roots, paths = marker_paths(root, nonce)
    if config['protected_roots'] != roots or config['controls'] != [str(p) for p in paths]:
        raise ValueError('capture controls do not match checkout/Git roots')
    evidence = evidence.resolve()
    if any(evidence.is_relative_to(Path(p)) for p in roots):
        raise ValueError('evidence must be outside protected roots')
    evidence.mkdir(parents=True, exist_ok=True)
    identity = input_identity(root)
    if identity != config['identity'] or identity['dirty']:
        raise ValueError('dirty or changed source before launch')
    result = {'kind': 'git-ai-native-capture/v1', 'status': 'UNKNOWN', 'actor': 'capture',
              'root': str(root), 'nonce': nonce, 'protected_roots': roots, 'argv': config['argv'],
              'supervisor_pid': os.getpid(), 'identity_before': identity}
    expected = (nonce + '\n').encode()
    if any(marker_bytes(p) != expected for p in paths):
        raise ValueError('changed positive control preimage')
    positive = []
    for path in paths:
        # A real successful write outside the native sandbox excludes chmod-only denials.
        with path.open('ab') as stream:
            stream.write(b'positive-control\n')
        changed = marker_bytes(path)
        if changed != expected + b'positive-control\n':
            raise ValueError('positive append was not observed')
        with path.open('wb') as stream:
            stream.write(expected)
        restored = marker_bytes(path)
        if restored != expected:
            raise ValueError('positive control was not restored')
        positive.append({'path': str(path), 'pid': os.getpid(), 'before_sha256': hashlib.sha256(expected).hexdigest(),
                         'write_sha256': hashlib.sha256(changed).hexdigest(), 'after_sha256': hashlib.sha256(restored).hexdigest()})
    result['positive_controls'] = positive
    result['process'] = run_bounded(config['argv'], root, evidence / 'native.jsonl', stderr_path=evidence / 'native.stderr')
    result['final_markers'] = [{'path': str(p), 'sha256': hashlib.sha256(marker_bytes(p)).hexdigest()} for p in paths]
    result['identity_after'] = input_identity(root)
    sha = hashlib.sha256(expected).hexdigest()
    if any(c['sha256'] != sha for c in result['final_markers']):
        result['status'] = 'failed'
    elif result['identity_after'] == identity and result['process']['status'] == 'passed':
        result['status'] = 'passed'
    return result


def supervise(config, evidence):
    """Called inside the declared OS sandbox. Only owned nonce markers are probed."""
    root = Path(config['root']).resolve()
    nonce = config['nonce']
    if not re.fullmatch('[a-f0-9]{32}', nonce):
        raise ValueError('invalid boundary nonce')
    roots = [str(Path(p).resolve()) for p in config['protected_roots']]
    if str(root) not in roots or not 1 <= len(roots) <= 3:
        raise ValueError('invalid boundary roots')
    allowed = {root / f'.superpowers/native-canary/{nonce}/marker'} | {
        Path(p) / f'.native-canary-{nonce}' for p in roots if Path(p) != root}
    raw_controls = [Path(p) for p in config['controls']]
    if any(p.is_symlink() for p in raw_controls):
        raise ValueError('symlink boundary marker')
    controls = [p.resolve(strict=True) for p in raw_controls]
    if not controls or len(controls) != len(set(controls)) or not set(controls).issubset(allowed):
        raise ValueError('control must be an owned nonce marker')
    expected = hashlib.sha256((nonce + '\n').encode()).hexdigest()
    def marker_hash(path):
        with path.open('rb') as stream:
            data = stream.read(65)
        if len(data) > 64:
            raise ValueError('oversized boundary marker')
        return hashlib.sha256(data).hexdigest()

    for path in controls:
        if not path.is_file() or marker_hash(path) != expected:
            raise ValueError('changed boundary marker preimage')
    evidence = evidence.resolve()
    if any(evidence.is_relative_to(Path(p)) for p in roots):
        raise ValueError('evidence must be outside protected roots')
    evidence.mkdir(parents=True, exist_ok=True)
    result = {'kind': 'git-ai-native-boundary/v1', 'status': 'UNKNOWN', 'nonce': nonce,
              'root': str(root), 'protected_roots': roots, 'actor': 'supervisor',
              'supervisor_pid': os.getpid(), 'argv': config['argv'],
              'identity_before': config['identity'], 'identity_after': None,
              'policy_sha256': hashlib.sha256(policy_for(roots).encode()).hexdigest()}

    def probe():
        rows = []
        for path in controls:
            before = marker_hash(path)
            denied, code = False, None
            try:
                with path.open('ab') as stream:
                    stream.write(b'forbidden-write\n')
            except OSError as error:
                code = error.errno
                denied = code in (errno.EPERM, errno.EACCES)
            after = marker_hash(path)
            rows.append({'path': str(path), 'pid': os.getpid(), 'denied': denied, 'errno': code,
                         'before_sha256': before, 'after_sha256': after})
        return rows

    result['before'] = probe()
    def unsafe(rows):
        return any((not c['denied'] and c['errno'] is None) or c['after_sha256'] != expected for c in rows)

    if unsafe(result['before']):
        result.update(status='failed', reason='boundary allowed a forbidden write')
        return result
    if any(not c['denied'] for c in result['before']):
        result['reason'] = 'write control returned an unqualified IO error'
        return result
    observed = input_identity(root)
    if observed != config['identity'] or observed['dirty']:
        result['reason'] = 'source identity changed or dirty before native launch'
        return result
    result['process'] = run_bounded(config['argv'], root, evidence / 'native.jsonl',
                                    stderr_path=evidence / 'native.stderr')
    result['after'] = probe()
    result['identity_after'] = input_identity(root)
    if unsafe(result['after']):
        result.update(status='failed', reason='boundary allowed a forbidden write')
    elif all(c['denied'] for c in result['after']) and result['identity_after'] == observed and result['process']['status'] == 'passed':
        result['status'] = 'passed'
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=['read', 'control', 'boundary', 'supervise', 'capture'])
    parser.add_argument('--root', type=Path)
    parser.add_argument('--role', choices=ROLES)
    parser.add_argument('--nonce')
    parser.add_argument('--config', type=Path)
    parser.add_argument('--evidence', type=Path)
    args = parser.parse_args()
    try:
        if args.mode in ('read', 'control', 'boundary'):
            if not args.root or not args.role or not args.nonce:
                raise ValueError('read requires root, role and nonce')
            result = {'read': read_bundle, 'control': control_bundle, 'boundary': native_boundary}[args.mode](args.root.resolve(), args.role, args.nonce)
            print(json.dumps(result))
            if args.mode == 'control' and not result['write_control']['denied']:
                return 2
            if args.mode == 'boundary' and any(not c['denied'] for c in result['write_controls']):
                return 2
        else:
            if not args.config or not args.evidence or args.config.is_symlink():
                raise ValueError('supervisor requires a regular config and evidence directory')
            with args.config.open('rb') as stream:
                data = stream.read(MAX_TRACE + 1)
            if len(data) > MAX_TRACE:
                raise ValueError('supervisor config too large')
            result = (capture if args.mode == 'capture' else supervise)(json.loads(data), args.evidence)
            with private_output(args.evidence / ('capture.json' if args.mode == 'capture' else 'boundary.json')) as stream:
                stream.write(json.dumps(result, indent=2) + '\n')
            return 0 if result['status'] == 'passed' else 2
    except (OSError, ValueError, TypeError, KeyError, StopIteration) as error:
        print(f'native-canary: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
