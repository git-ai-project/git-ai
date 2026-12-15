#!/usr/bin/env python3
"""Optional local evidence for the existing Taskfile, without publishing anything."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import select
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time

VERSION = 1
MAX_LOG_BYTES = 64 * 1024 * 1024
HARNESS_ROOT = Path(__file__).resolve().parent.parent
HARNESS_FILES = ('scripts/contribution_preflight.py',
                 'scripts/tests/test_contribution_preflight.py',
                 'docs/contribution-preflight.md', '.github/PULL_REQUEST_TEMPLATE.md')
SUMMARY = re.compile(r'test result: ok\. (\d+) passed; 0 failed; \d+ ignored; '
                     r'\d+ measured; \d+ filtered out; finished in \d+(?:\.\d+)?s\r?\n')
ANSI_SGR = re.compile(r'\x1b\[[0-9;]*m')


def digest(data):
    return hashlib.sha256(data).hexdigest()


def file_digest(path):
    with path.open('rb') as stream:
        result = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            result.update(chunk)
    return result.hexdigest()


def harness_identity():
    return {'version': VERSION, 'files': {
        name: file_digest(HARNESS_ROOT / name) if (HARNESS_ROOT / name).is_file() else None
        for name in HARNESS_FILES}}


def git(repo, *args):
    # Fixed number of batched Git calls per snapshot, never one spawn per file.
    env = dict(os.environ, GIT_OPTIONAL_LOCKS='0', GIT_TRACE2='0',
               GIT_TRACE2_EVENT='0', GIT_TRACE2_PERF='0')
    return subprocess.check_output(['git', '-C', str(repo), *args], env=env,
                                   stderr=subprocess.PIPE, timeout=30, cwd=repo)


def snapshot(repo):
    head = git(repo, 'rev-parse', '--verify', 'HEAD').decode().strip()
    index = git(repo, 'ls-files', '--stage', '-z')
    if any(entry.startswith(b'160000 ') for entry in index.split(b'\0')):
        raise ValueError('submodules are not supported by this snapshot')
    paths = git(repo, 'ls-files', '--cached', '--others', '--exclude-standard', '-z')
    entries = []
    visible = set(paths.split(b'\0')) - {b''}
    for name in sorted(visible):
        path = repo / os.fsdecode(name)
        if not path.parent.resolve().is_relative_to(repo):
            raise ValueError('a working file has a parent outside the repository')
        try:
            info = path.lstat()
        except FileNotFoundError:
            value = ['missing']
        else:
            if stat.S_ISLNK(info.st_mode):
                target = path.resolve(strict=True)
                if (not target.is_relative_to(repo) or not target.is_file() or
                        os.fsencode(target.relative_to(repo)) not in visible):
                    raise ValueError('symlink target is outside visible regular working files')
                value = ['symlink', digest(os.fsencode(os.readlink(path))),
                         os.fsencode(target.relative_to(repo)).hex()]
            elif stat.S_ISREG(info.st_mode):
                value = ['file', stat.S_IMODE(info.st_mode), file_digest(path)]
            else:
                raise ValueError('unsupported working file type')
        entries.append([name.hex(), value])
    # Includes effective Git rules, but never stores their values or file contents.
    config = git(repo, 'config', '--null', '--list', '--show-origin')
    return {'head': head, 'index': digest(index),
            'worktree': digest(json.dumps(entries, sort_keys=True).encode()),
            'git_config': digest(config)}


def executable(command, repo):
    search_path = os.pathsep.join(str((repo / part).resolve()) for part in os.get_exec_path())
    if os.sep in command and not os.path.isabs(command):
        command = str(repo / command)
    path = shutil.which(command, path=search_path)
    if not path:
        raise ValueError('missing selected prerequisite')
    return str(Path(path).absolute())


def prerequisites(task, repo):
    result = {'python': platform.python_version(), 'platform': platform.platform()}
    for name, command in (('task', task), ('git', 'git'), ('cargo', 'cargo'), ('rustc', 'rustc')):
        path = executable(command, repo)
        version = subprocess.check_output([path, '--version'], stderr=subprocess.STDOUT,
                                          timeout=30, cwd=repo).decode().strip()
        result[name] = {'path': str(Path(path).absolute()), 'version': version,
                        'sha256': file_digest(Path(path))}
    # Cargo dispatches these separately; the rustup proxy alone does not identify
    # the selected toolchain's formatter/linter or prove they remain installed.
    for component in ('fmt', 'clippy'):
        command = [result['cargo']['path'], component, '--version']
        version = subprocess.check_output(command, stderr=subprocess.STDOUT,
                                          timeout=30, cwd=repo).decode().strip()
        result[component] = {'command': command, 'version': version}
    return result


def plan(task, filters):
    commands = [[task, 'fmt', '--force'], [task, 'lint', '--force']]
    for test_filter in filters or ['']:
        commands.append([task, 'test', '--force', 'TEST_FILTER=' + test_filter,
                         'CARGO_TEST_ARGS=', 'EXTRA_TEST_BINARY_ARGS=', 'SUBTASK_BINARY_ARGS=',
                         'NO_CAPTURE=false'])
    return commands


def log_evidence(log, is_test):
    info = log.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_LOG_BYTES:
        raise ValueError('log is not a regular file within the output limit')
    with log.open('rb') as stream:
        data = stream.read(MAX_LOG_BYTES + 1)
    if len(data) > MAX_LOG_BYTES:
        raise ValueError('log exceeds output limit')
    result = {'status': 'passed', 'sha256': digest(data)}
    # Task can emit an SGR reset immediately before a captured test summary.
    # Parse its displayed text while retaining the complete raw-byte digest.
    try:
        output = ANSI_SGR.sub('', data.decode('utf-8'))
    except UnicodeDecodeError:
        result.update(status='unknown', reason='output is not valid UTF-8')
        if is_test:
            result['tests_passed'] = 0
        return result
    if any((ord(c) < 32 and c not in '\t\r\n') or 127 <= ord(c) <= 159 for c in output):
        result.update(status='unknown', reason='unsupported terminal control in output')
    # Match diagnostic lines, not filter names in Task echoes or Rust test names.
    if re.search(r'(?im)^(?:warning:\s*)?(?:output\s+(?:(?:was|is|has been)\s+)?'
                 r'truncated\b|truncated\s+output\b|output\s+truncation\b)', output):
        result.update(status='unknown', reason='output reports truncation')
    if is_test:
        summaries = [SUMMARY.fullmatch(line) for line in output.splitlines(keepends=True)
                     if line.startswith('test result:')]
        result['tests_passed'] = sum(int(match[1]) for match in summaries if match)
        if not result['tests_passed'] or not all(summaries):
            result.update(status='unknown', reason='no complete nonzero passing Rust test summary')
    return result


def execute(command, repo, directory, number, timeout):
    log = directory / ('%02d.log' % number)
    result = {'command': command, 'status': 'unknown', 'log': log.name}
    start = time.monotonic()
    with log.open('xb') as stream:
        try:
            process = subprocess.Popen(command, cwd=repo, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                       start_new_session=True)
            try:
                written = 0
                while True:
                    remaining = timeout - (time.monotonic() - start)
                    if remaining <= 0:
                        raise subprocess.TimeoutExpired(command, timeout)
                    if not select.select([process.stdout], [], [], remaining)[0]:
                        raise subprocess.TimeoutExpired(command, timeout)
                    chunk = os.read(process.stdout.fileno(), 65536)
                    if not chunk:
                        remaining = timeout - (time.monotonic() - start)
                        if remaining <= 0:
                            raise subprocess.TimeoutExpired(command, timeout)
                        result['exit_code'] = process.wait(timeout=remaining)
                        break
                    room = MAX_LOG_BYTES - written
                    stream.write(chunk[:room])
                    written += min(len(chunk), room)
                    if len(chunk) > room:
                        result['reason'] = 'output limit exceeded, process group killed'
                        break
            except (subprocess.TimeoutExpired, KeyboardInterrupt):
                result['reason'] = 'timed out or interrupted, process group killed'
            finally:
                if 'exit_code' not in result:
                    try:
                        os.killpg(process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    process.wait()
                process.stdout.close()
        except OSError:
            result['reason'] = 'could not start command'
    result['seconds'] = round(time.monotonic() - start, 3)
    evidence = log_evidence(log, command[1] == 'test')
    result['sha256'] = evidence['sha256']
    if 'exit_code' in result:
        result['status'] = 'passed' if result['exit_code'] == 0 else 'failed'
    # Parse complete on-disk output, never a terminal excerpt or a Task exit alone.
    if result['status'] == 'passed':
        result.update(evidence)
    if command[1] == 'test':
        result['tests_passed'] = evidence['tests_passed']
    return result


def verify(report_path, repo, task, test_filters=None):
    report = json.loads(report_path.read_text())
    if report['schema'] != VERSION or report['status'] != 'passed':
        raise ValueError('report is not a passing report of this schema')
    if report['repo'] != str(repo) or report['harness'] != harness_identity():
        raise ValueError('repository or harness changed')
    if report['before'] != report['after'] or snapshot(repo) != report['after']:
        raise ValueError('Git inputs changed')
    # Only the caller/PATH can select a program. Never execute a report path.
    selected_task = executable(task, repo)
    if selected_task != report['task']:
        raise ValueError('report does not match the caller-selected Task executable')
    if test_filters is not None and test_filters != report['test_filters']:
        raise ValueError('report does not match the requested test scope')
    if prerequisites(selected_task, repo) != report['prerequisites']:
        raise ValueError('prerequisites changed')
    expected = plan(selected_task, report['test_filters'])
    if [step['command'] for step in report['steps']] != expected:
        raise ValueError('required steps omitted or changed')
    for step in report['steps']:
        if step['status'] != 'passed' or step['exit_code'] != 0:
            raise ValueError('step did not pass')
        log = report_path.parent / step['log']
        if log.parent != report_path.parent:
            raise ValueError('log missing or changed')
        evidence = log_evidence(log, step['command'][1] == 'test')
        if evidence['sha256'] != step['sha256'] or evidence['status'] != 'passed':
            raise ValueError('log missing, changed or inconsistent with a passing check')
        if step['command'][1] == 'test' and evidence['tests_passed'] != step['tests_passed']:
            raise ValueError('test count does not match log')
    # A second snapshot detects changes during revalidation too.
    if snapshot(repo) != report['after']:
        raise ValueError('Git inputs changed during revalidation')
    return report['test_filters']


def run(args, repo):
    git_dir = Path(git(repo, 'rev-parse', '--absolute-git-dir').decode().strip())
    destination = (args.output_dir or git_dir / 'contribution-preflight').resolve()
    if destination.is_relative_to(repo) and not destination.is_relative_to(git_dir):
        raise ValueError('output directory must be outside working files')
    destination.mkdir(parents=True, exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix='run-', dir=destination))
    report_path = directory / 'report.json'
    report = {'schema': VERSION, 'status': 'unknown', 'repo': str(repo),
              'harness': harness_identity(), 'task': args.task,
              'test_filters': args.test_filter, 'steps': [],
              'commands': plan(args.task, args.test_filter),
              'timeout_seconds_per_command': args.timeout,
              'started_utc': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}
    try:
        report['before'] = snapshot(repo)
        if snapshot(repo) != report['before']:
            raise ValueError('Git inputs changed during initial snapshot')
        report['prerequisites'] = prerequisites(args.task, repo)
        report['task'] = report['prerequisites']['task']['path']
        commands = plan(report['task'], args.test_filter)
        report['commands'] = commands
        for number, command in enumerate(commands, 1):
            print('Checking: ' + ' '.join(command), file=sys.stderr, flush=True)
            step = execute(command, repo, directory, number, args.timeout)
            report['steps'].append(step)
            report['after'] = snapshot(repo)
            if report['after'] != report['before'] or harness_identity() != report['harness']:
                raise ValueError('Git inputs or harness changed during checks')
            if step['status'] != 'passed':
                report['status'] = step['status']
                break
        else:
            report['status'] = 'passed'
    except (OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt) as error:
        # Do not echo subprocess stderr, config values, file contents or environment.
        report['status'] = 'unknown'
        report['reason'] = str(error) if isinstance(error, ValueError) else type(error).__name__
    finally:
        try:
            report['after'] = snapshot(repo)
            if 'prerequisites' in report and prerequisites(report['task'], repo) != report['prerequisites']:
                report['status'] = 'unknown'
                report['reason'] = 'prerequisites changed during checks'
            if report.get('before') != report['after']:
                report['status'] = 'unknown'
                report['reason'] = 'Git inputs changed'
        except (OSError, ValueError, subprocess.SubprocessError):
            report['status'] = 'unknown'
            report['reason'] = 'final input or prerequisite check unavailable'
        for command in report['commands'][len(report['steps']):]:
            report['steps'].append({'command': command, 'status': 'unknown', 'reason': 'not run'})
        report_path.write_text(json.dumps(report, indent=2) + '\n')
    print(report_path)
    return 0 if report['status'] == 'passed' else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', '--root', required=True, type=Path, help='explicit target checkout')
    parser.add_argument('--task', default='task', help='caller-trusted Task executable in both modes (default: PATH)')
    parser.add_argument('--test-filter', action='append', default=[], help='focused test scopes; in verify mode these must match the report')
    parser.add_argument('--timeout', type=float, default=3600, help='deadline per command in seconds')
    parser.add_argument('--output-dir', type=Path, help='external output directory (default: worktree Git directory)')
    parser.add_argument('--verify', type=Path, help='revalidate an existing report without running checks')
    args = parser.parse_args()
    if os.name != 'posix':
        parser.error('this optional helper currently requires POSIX process groups')
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error('--timeout must be finite and positive')
    if any(os.environ.get(key) for key in ('GIT_DIR', 'GIT_WORK_TREE', 'GIT_INDEX_FILE')):
        parser.error('unset GIT_DIR, GIT_WORK_TREE and GIT_INDEX_FILE')
    repo = args.repo.resolve()
    os.umask(0o077)
    try:
        if Path(git(repo, 'rev-parse', '--show-toplevel').decode().strip()).resolve() != repo:
            raise ValueError('--repo must name the checkout root')
        if args.verify:
            filters = verify(args.verify.resolve(), repo, args.task, args.test_filter or None)
            scope = json.dumps(filters) if filters else 'full suite'
            print('Report still matches the checked inputs (scope: ' + scope + ')')
            return 0
        return run(args, repo)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        print('Preflight unavailable or report no longer valid. No passing evidence.', file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
