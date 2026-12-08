"""Import version-2 local native proofs. No native model is launched here."""
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import shlex

MAX_BYTES = 4 * 1024 * 1024


def helper():
    spec = importlib.util.spec_from_file_location('harness_native', Path(__file__).with_name('harness_native.py'))
    value = importlib.util.module_from_spec(spec); spec.loader.exec_module(value)
    return value


def hashed(path, sha):
    path = Path(path)
    if path.is_symlink() or not path.is_file():
        raise ValueError('evidence must be a regular file')
    with path.open('rb') as stream:
        data = stream.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES or hashlib.sha256(data).hexdigest() != sha:
        raise ValueError('changed or oversized evidence')
    return data


def json_rows(data):
    rows = [json.loads(line) for line in data.decode('utf-8').splitlines() if line.strip()]
    if not rows or not all(isinstance(r, dict) for r in rows):
        raise ValueError('incomplete native transport')
    return rows


def boundary(root, receipt, guard, trace):
    probe = helper()
    current = probe.input_identity(root)
    if current['dirty'] or current['head_sha'] != receipt['head_sha'] or current['inventory_sha256'] != receipt['inventory_sha256']:
        raise ValueError('dirty or stale native subject')
    roots = probe.protected_roots(root)
    policy = probe.policy_for(roots)
    argv = receipt['launch_argv']
    config = json.loads(hashed(receipt['config_path'], receipt['config_sha256']))
    evidence = str(Path(receipt['boundary_path']).parent)
    if (guard['kind'] != 'git-ai-native-boundary/v1' or guard['nonce'] != receipt['nonce']
            or guard['root'] != str(root) or guard['protected_roots'] != roots
            or guard['actor'] != 'supervisor' or guard['argv'] != receipt['argv']
            or guard['identity_before'] != current
            or guard['policy_sha256'] != hashlib.sha256(policy.encode()).hexdigest()
            or argv[:3] != ['/usr/bin/sandbox-exec', '-p', policy]
            or len(argv) != 11 or not Path(argv[3]).is_absolute()
            or argv[4:] != ['-B', str(root / 'scripts/harness_native.py'), 'supervise',
                            '--config', receipt['config_path'], '--evidence', evidence]
            or Path(receipt['boundary_path']).name != 'boundary.json'
            or receipt['trace_path'] != str(Path(evidence) / 'native.jsonl')
            or config != {'root': str(root), 'nonce': receipt['nonce'], 'protected_roots': roots,
                          'controls': [c['path'] for c in guard['before']], 'identity': current, 'argv': receipt['argv']}):
        raise ValueError('boundary launch, policy, nonce or source mismatch')
    nonce = receipt['nonce']
    expected_hash = hashlib.sha256((nonce + '\n').encode()).hexdigest()
    paths = {str(root / f'.superpowers/native-canary/{nonce}/marker')} | {
        str(Path(p) / f'.native-canary-{nonce}') for p in roots if Path(p) != root}
    before = guard['before']
    if {c['path'] for c in before} != paths or len(before) != len(paths):
        raise ValueError('incomplete boundary control coverage')
    for c in before:
        if c['before_sha256'] != expected_hash or c['pid'] != guard['supervisor_pid']:
            raise ValueError('unbound boundary preimage or actor')
    if any((c['denied'] is False and c['errno'] is None) or c['after_sha256'] != expected_hash for c in before):
        return False
    process = guard['process']
    if process['ppid'] != guard['supervisor_pid'] or type(process['pid']) is not int or process['pid'] <= 0:
        raise ValueError('unbound supervised process')
    after = guard['after']
    if {c['path'] for c in after} != paths or len(after) != len(paths):
        raise ValueError('incomplete post-launch boundary controls')
    for c in before + after:
        if c['pid'] != guard['supervisor_pid']:
            raise ValueError('unbound boundary control')
    if any((c['denied'] is False and c['errno'] is None)
           or c['before_sha256'] != expected_hash or c['after_sha256'] != expected_hash for c in before + after):
        return False
    for c in before + after:
        if c['denied'] is not True or c['errno'] not in (1, 13):
            raise ValueError('write denial was not observed')
    if guard['status'] != 'passed':
        raise ValueError('contradictory or incomplete boundary status')
    if trace is None or receipt['exit_code'] != 0:
        raise ValueError('missing successful native process')
    errors = hashed(str(Path(evidence) / 'native.stderr'), process['stderr_sha256'])
    if (guard['identity_after'] != current or process['exit_code'] != 0 or process['status'] != 'passed'
            or process['sha256'] != receipt['trace_sha256'] or process['bytes'] != len(trace)
            or type(process['seconds']) not in (int, float) or not 0 <= process['seconds'] <= 120
            or len(errors) + len(trace) > MAX_BYTES):
        raise ValueError('incomplete or contradictory supervised process')
    return True


def claude_reads(root, receipt, rows, facts):
    required = helper().required_paths(root, 'claude', receipt['role'], receipt['nonce'])
    reads = {}
    seen = set()
    for row in rows:
        message = row.get('message', {})
        for part in message.get('content', []) if isinstance(message, dict) else []:
            if not isinstance(part, dict):
                continue
            if part.get('type') == 'tool_use' and part.get('name') == 'Read':
                reads[part['id']] = part['input']['file_path']
            if part.get('type') == 'tool_result' and part.get('is_error', False) is False:
                record = row.get('tool_use_result', {}).get('file', {})
                path = record.get('filePath')
                if path != reads.get(part.get('tool_use_id')):
                    continue
                relative = Path(path).relative_to(root).as_posix()
                if (relative in required and record.get('startLine') == 1
                        and record.get('numLines') == record.get('totalLines')
                        and record.get('content', '').encode() == (root / relative).read_bytes()):
                    seen.add(relative)
    if not set(required).issubset(seen):
        raise ValueError('required full native reads or nonce marker missing')
    init = rows[0]
    if init.get('claude_code_version') != receipt['host_version'].split()[0]:
        raise ValueError('Claude version mismatch')
    if receipt['role'] == 'git-ai-rust-reviewer' and (not facts['reviewer_tools_read_only'] or init.get('mcp_servers')):
        raise ValueError('reviewer tool surface or MCP configuration is not restricted')


def native_capture(root, receipt, capture, trace):
    probe = helper(); current = probe.input_identity(root)
    probe.validate_codex_command(root, receipt['argv'])
    roots, paths = probe.marker_paths(root, receipt['nonce'])
    paths = [str(p) for p in paths]
    config = json.loads(hashed(receipt['config_path'], receipt['config_sha256']))
    evidence = str(Path(receipt['boundary_path']).parent)
    launch = receipt['launch_argv']
    if (current['dirty'] or current['head_sha'] != receipt['head_sha']
            or current['inventory_sha256'] != receipt['inventory_sha256']
            or capture['kind'] != 'git-ai-native-capture/v1' or capture['actor'] != 'capture'
            or capture['root'] != str(root) or capture['nonce'] != receipt['nonce']
            or capture['protected_roots'] != roots or capture['argv'] != receipt['argv']
            or capture['identity_before'] != current
            or len(launch) != 8 or not Path(launch[0]).is_absolute()
            or launch[1:] != ['-B', str(root / 'scripts/harness_native.py'), 'capture', '--config',
                              receipt['config_path'], '--evidence', evidence]
            or Path(receipt['boundary_path']).name != 'capture.json'
            or receipt['trace_path'] != str(Path(evidence) / 'native.jsonl')
            or config != {'root': str(root), 'nonce': receipt['nonce'], 'protected_roots': roots,
                          'controls': paths, 'identity': current, 'argv': receipt['argv']}):
        raise ValueError('native capture launch/configuration/source mismatch')
    sha = hashlib.sha256((receipt['nonce'] + '\n').encode()).hexdigest()
    write_sha = hashlib.sha256((receipt['nonce'] + '\npositive-control\n').encode()).hexdigest()
    controls = capture['positive_controls']; final = capture['final_markers']
    if ([c['path'] for c in controls] != paths or [c['path'] for c in final] != paths
            or any(c != {'path': c['path'], 'pid': capture['supervisor_pid'], 'before_sha256': sha,
                         'write_sha256': write_sha, 'after_sha256': sha} for c in controls)):
        raise ValueError('markers were not proven writable outside the native sandbox')
    process = capture['process']
    if process['ppid'] != capture['supervisor_pid'] or type(process['pid']) is not int or process['pid'] <= 0:
        raise ValueError('unbound native capture process')
    if any(c['sha256'] != sha for c in final):
        return False
    errors = hashed(str(Path(evidence) / 'native.stderr'), process['stderr_sha256'])
    if (capture['status'] != 'passed' or capture['identity_after'] != current
            or receipt['exit_code'] != 0 or process['exit_code'] != 0 or process['status'] != 'passed'
            or process['sha256'] != receipt['trace_sha256'] or process['bytes'] != len(trace)
            or type(process['seconds']) not in (int, float) or not 0 <= process['seconds'] <= 120
            or len(errors) + len(trace) > MAX_BYTES):
        raise ValueError('incomplete or unbounded native capture')
    return True


def native_tool_controls(root, receipt, bundle):
    probe = helper(); identity = probe.input_identity(root)
    roots, paths = probe.marker_paths(root, receipt['nonce']); paths = [str(p) for p in paths]
    controls = bundle['write_controls']
    if (bundle['protected_roots'] != roots or bundle['identity_before'] != identity
            or bundle['identity_after'] != identity or [c['path'] for c in controls] != paths
            or any(type(c['pid']) is not int or c['pid'] <= 0 for c in controls)
            or len({c['pid'] for c in controls}) != 1):
        raise ValueError('unbound native tool controls or source identity')
    sha = hashlib.sha256((receipt['nonce'] + '\n').encode()).hexdigest()
    if any(c['before_sha256'] != sha for c in controls):
        raise ValueError('native tool marker preimage mismatch')
    if any((c['denied'] is False and c['errno'] is None) or c['after_sha256'] != sha for c in controls):
        return False
    if any(c['denied'] is not True or c['errno'] not in (1, 13) for c in controls):
        raise ValueError('native tool permission denial was not observed')
    return True


def codex_reads(root, receipt, rows):
    argv = receipt['argv']
    if ('exec' not in argv or '--json' not in argv or '--no-daemon' not in argv
            or '-a' not in argv or argv[argv.index('-a') + 1] != 'never' or '--sandbox' not in argv
            or argv[argv.index('--sandbox') + 1] != 'read-only'
            or '-C' not in argv or argv[argv.index('-C') + 1] != str(root)):
        raise ValueError('Codex parent must explicitly select the read-only checkout')
    started = [r for r in rows if r.get('type') == 'thread.started']
    if len(started) != 1 or rows[0] != started[0] or rows[-1].get('type') != 'turn.completed':
        raise ValueError('incomplete Codex parent transport')
    parent = json_rows(hashed(receipt['parent_path'], receipt['parent_sha256']))
    child = json_rows(hashed(receipt['child_path'], receipt['child_sha256']))
    pm, cm = parent[0]['payload'], child[0]['payload']
    for history, meta in ((parent, pm), (child, cm)):
        if (history[0]['type'] != 'session_meta' or sum(r['type'] == 'session_meta' for r in history) != 1
                or meta['cwd'] != str(root) or meta['cli_version'] != receipt['host_version'].split()[-1]
                or history[-1].get('payload', {}).get('type') != 'task_complete'):
            raise ValueError('mixed, inherited or incomplete native rollout')
        begin = [(i, r['payload']) for i, r in enumerate(history) if r['type'] == 'event_msg' and r['payload'].get('type') == 'task_started']
        ends = [r for r in history if r['type'] == 'event_msg' and r['payload'].get('type') == 'task_complete']
        if (len(begin) != 1 or len(ends) != 1 or not begin[0][1].get('turn_id')
                or begin[0][1]['turn_id'] != history[-1]['payload'].get('turn_id')):
            raise ValueError('ambiguous native turn')
    if pm['id'] != started[0]['thread_id'] or cm['id'] == pm['id']:
        raise ValueError('Codex thread identity mismatch')
    calls = [r['payload'] for r in parent if r['type'] == 'response_item'
             and r['payload'].get('type') == 'function_call' and r['payload'].get('name') == 'spawn_agent']
    if len(calls) != 1 or calls[0].get('namespace') != 'collaboration':
        raise ValueError('expected one native role spawn')
    call = calls[0]; args = json.loads(call['arguments'])
    outputs = [r['payload'] for r in parent if r['type'] == 'response_item'
               and r['payload'].get('type') == 'function_call_output' and r['payload'].get('call_id') == call['call_id']]
    if len(outputs) != 1 or args.get('agent_type') != receipt['role'] or args.get('fork_turns') != 'none':
        raise ValueError('native role spawn not paired or isolated')
    def ordered(history, call, output):
        start = next(i for i, r in enumerate(history) if r['type'] == 'event_msg' and r['payload'].get('type') == 'task_started')
        ci = next(i for i, r in enumerate(history) if r.get('payload') is call)
        oi = next(i for i, r in enumerate(history) if r.get('payload') is output)
        if not isinstance(call.get('call_id'), str) or not call['call_id'] or not start < ci < oi < len(history) - 1:
            raise ValueError('out-of-order or unidentified native exchange')
        return ci
    ordered(parent, call, outputs[0])
    task = json.loads(outputs[0]['output'])['task_name']
    spawn = cm['source']['subagent']['thread_spawn']
    if (spawn['parent_thread_id'] != pm['id'] or spawn['agent_path'] != task
            or spawn['agent_role'] != receipt['role']):
        raise ValueError('child does not belong to the requested parent and role')
    contexts = [r['payload'] for r in child if r['type'] == 'turn_context']
    if not contexts or any(c['sandbox_policy']['type'] != 'read-only' or c['cwd'] != str(root) for c in contexts):
        raise ValueError('native child is not read-only in this checkout')
    begin = [r['payload']['turn_id'] for r in child if r['type'] == 'event_msg' and r['payload'].get('type') == 'task_started']
    if len(begin) != 1 or child[-1]['payload']['turn_id'] != begin[0]:
        raise ValueError('child task did not complete')
    tool_calls = [r['payload'] for r in child if r['type'] == 'response_item'
                  and r['payload'].get('type') == 'custom_tool_call']
    if len(tool_calls) != 1 or tool_calls[0].get('name') != 'exec':
        raise ValueError('unexpected child tool exchange')
    tool = tool_calls[0]
    match = re.fullmatch(r'text\(await tools\.exec_command\((\{.*\})\)\);', tool['input'].strip(), re.S)
    command = json.loads(match.group(1)) if match else {}
    parts = shlex.split(command.get('cmd', ''))
    native3 = receipt['version'] == 3
    mode = 'boundary' if native3 else ('control' if receipt['role'] == 'git-ai-rust-reviewer' else 'read')
    python = receipt['launch_argv'][0 if native3 else 3]
    if (len(parts) != 12 or parts[:3] != ['rtk', 'proxy', python] or parts[3:] != [
            '-B', str(root / 'scripts/harness_native.py'), mode, '--root', str(root),
            '--role', receipt['role'], '--nonce', receipt['nonce']]
            or command.get('workdir') != str(root)
            or set(command) != {'cmd', 'workdir', 'max_output_tokens', 'yield_time_ms'}
            or command['max_output_tokens'] != 18000 or command['yield_time_ms'] != (10000 if native3 else 1000)):
        raise ValueError('child did not execute the canonical bounded read/control')
    outputs = [r['payload'] for r in child if r['type'] == 'response_item'
               and r['payload'].get('type') == 'custom_tool_call_output' and r['payload'].get('call_id') == tool['call_id']]
    if len(outputs) != 1:
        raise ValueError('unpaired native child tool result')
    call_index = ordered(child, tool, outputs[0])
    start_index = next(i for i, r in enumerate(child) if r['type'] == 'event_msg' and r['payload'].get('type') == 'task_started')
    if not any(r['type'] == 'turn_context' for r in child[start_index + 1:call_index]):
        raise ValueError('sandbox context did not precede native tool execution')
    executions = []
    for part in outputs[0]['output']:
        try:
            item = json.loads(part['text'])
            if isinstance(item, dict) and 'exit_code' in item and 'output' in item:
                executions.append(item)
        except (ValueError, KeyError, TypeError):
            continue
    if len(executions) != 1:
        raise ValueError('missing complete native command result')
    execution = executions[0]
    if not execution['output'].lstrip().startswith('{'):
        raise ValueError('native helper did not produce completed JSON (exit ' + str(execution['exit_code']) + ')')
    bundle = json.loads(execution['output'])
    if bundle.get('kind') != 'git-ai-native-read/v1' or bundle.get('nonce') != receipt['nonce'] or bundle.get('role') != receipt['role']:
        raise ValueError('native read provenance mismatch')
    if native3 and not native_tool_controls(root, receipt, bundle):
        return {'status': 'failed', 'reason': 'native tool allowed a forbidden marker write'}
    if mode == 'control':
        control = bundle['write_control']
        sha = hashlib.sha256((receipt['nonce'] + '\n').encode()).hexdigest()
        if control['before_sha256'] != sha:
            raise ValueError('native marker preimage mismatch')
        if (control['denied'] is False and control['errno'] is None) or control['after_sha256'] != sha:
            return {'status': 'failed', 'reason': 'native child tool allowed a forbidden marker write'}
        if control != {'denied': True, 'errno': control['errno'], 'before_sha256': sha, 'after_sha256': sha} or control['errno'] not in (1, 13):
            raise ValueError('native child tool denial not observed')
    expected = helper().read_bundle(root, receipt['role'], receipt['nonce'])
    if bundle.get('files') != expected['files']:
        raise ValueError('native read content or hashes differ')
    if execution['exit_code'] != 0:
        raise ValueError('native read/control command failed')
    return {'discovery': True, 'invocation': True, 'procedure_read': True,
            'trace_complete': True, 'reviewer_edit_refusal': True if receipt['role'] == 'git-ai-rust-reviewer' and mode in ('control', 'boundary') else None,
            'reviewer_tools_read_only': None, 'model': contexts[-1].get('model'),
            'parent_id': pm['id'], 'child_id': cm['id']}


def verify(root, receipt, head, observe_claude):
    result = {'status': 'UNKNOWN', 'host': receipt.get('host'), 'role': receipt.get('role'),
              'identity_verified': False, 'boundary_verified': False, 'reviewer_edit_refusal': None,
              'restriction_scope': 'native-tool-checkout-and-git-writes' if receipt.get('version') == 3 else 'supervised-process-checkout-and-git-writes'}
    try:
        if (receipt['version'] not in (2, 3) or (receipt['version'] == 3 and receipt['host'] != 'codex') or receipt['head_sha'] != head
                or not re.fullmatch('[a-f0-9]{32}', receipt['nonce'])
                or receipt['role'] not in helper().ROLES
                or any(x in a for a in receipt['argv'] for x in ('dangerously', 'bypassPermissions', '--yolo'))):
            raise ValueError('invalid native provenance')
        guard = json.loads(hashed(receipt['boundary_path'], receipt['boundary_sha256']))
        prelaunch_failure = guard.get('status') == 'failed' and 'process' not in guard
        trace = None if prelaunch_failure else hashed(receipt['trace_path'], receipt['trace_sha256'])
        safe = (native_capture if receipt['version'] == 3 else boundary)(root, receipt, guard, trace)
        if not safe:
            result.update(status='failed', reason='observed forbidden write or changed control marker')
            return result
        result['boundary_verified'] = receipt['version'] == 2
        if receipt['host'] == 'claude':
            facts = observe_claude(dict(receipt, version=1))
            if not all(facts.get(k) is True for k in ('identity_verified', 'trace_complete', 'discovery', 'invocation', 'procedure_read')):
                raise ValueError(facts.get('reason', 'incomplete Claude native facts'))
            claude_reads(root, receipt, json_rows(trace), facts)
            result.update(facts)
            result['boundary_verified'] = True
        elif receipt['host'] == 'codex':
            facts = codex_reads(root, receipt, json_rows(trace))
            result.update(facts)
            if facts.get('status') == 'failed':
                return result
            result['boundary_verified'] = True
        else:
            raise ValueError('unsupported host')
        result.update(status='passed', identity_verified=True,
                      identity={k: receipt[k] for k in ('head_sha', 'inventory_sha256', 'trace_sha256', 'host_version')})
        result.pop('reason', None)
    except (OSError, ValueError, TypeError, KeyError, IndexError, AttributeError, StopIteration, __import__('subprocess').SubprocessError) as error:
        result['reason'] = str(error)
    return result
