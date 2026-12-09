#!/usr/bin/env python3
"""Render optional project agents/skills. Never install or activate a host."""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import sys
import tempfile
import tomllib

INVENTORY = '.harness-generated.json'
MAX_FILE = 1024 * 1024
MAX_RESOURCES = 128
NAME = re.compile(r'[a-z][a-z0-9-]{0,63}')
RESERVED = {'CON', 'PRN', 'AUX', 'NUL'} | {f'{prefix}{i}' for prefix in ('COM', 'LPT') for i in range(1, 10)}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def safe_path(root, relative):
    if (not isinstance(relative, str) or not relative or '\\' in relative
            or any(ord(c) < 32 for c in relative)
            or PurePosixPath(relative).is_absolute()
            or any(p in ('', '.', '..') or p.endswith(('.', ' '))
                   or any(c in p for c in ':*?"<>|') or p.split('.')[0].upper() in RESERVED
                   for p in relative.split('/'))):
        raise ValueError('unsafe relative path')
    path = root
    parts = relative.split('/')
    for index, part in enumerate(parts):
        path /= part
        if path.is_symlink():
            raise ValueError('symlink refused')
        if index < len(parts) - 1 and path.exists() and not path.is_dir():
            raise ValueError('parent is not a directory')
    if path.exists() and not path.is_file():
        raise ValueError('expected regular file')
    return path


def read_file(root, relative):
    path = safe_path(root, relative)
    with path.open('rb') as stream:
        data = stream.read(MAX_FILE + 1)
    if len(data) > MAX_FILE:
        raise ValueError('resource too large')
    return data


def record(value, fields):
    if not isinstance(value, dict) or set(value) != set(fields):
        raise ValueError('unknown or missing manifest fields')


def names(records):
    result = set()
    if not isinstance(records, list) or not records or len(records) > 16:
        raise ValueError('invalid manifest collection')
    for item in records:
        if (not isinstance(item, dict) or not isinstance(item.get('name'), str)
                or not NAME.fullmatch(item['name']) or item['name'] in result):
            raise ValueError('invalid or duplicate name')
        result.add(item['name'])
    return result


def skill_metadata(document, name):
    header = re.match(r'\A---\n(.*?)\n---\n', document, re.S)
    if not header:
        raise ValueError('missing skill frontmatter')
    lines = header[1].splitlines()
    if len(lines) != 2 or not lines[0].startswith('name: ') or not lines[1].startswith('description: '):
        raise ValueError('skill frontmatter requires name and quoted description')
    description = json.loads(lines[1].split(': ', 1)[1])
    if lines[0] != 'name: ' + name or not isinstance(description, str) or not description.strip():
        raise ValueError('invalid skill metadata')
    return description


def expected_outputs(root):
    manifest_bytes = read_file(root, 'harness/manifest.json')
    manifest = json.loads(manifest_bytes)
    record(manifest, ('version', 'agents', 'skills'))
    if type(manifest['version']) is not int or manifest['version'] != 1:
        raise ValueError('unsupported manifest version')
    names(manifest['agents'])
    skill_names = names(manifest['skills'])
    outputs = {}
    sources = {'harness/manifest.json': digest(manifest_bytes)}

    def source(relative):
        data = read_file(root, relative)
        sources[relative] = digest(data)
        return data

    resource_count = 0
    for skill in manifest['skills']:
        record(skill, ('name', 'files'))
        name, files = skill['name'], skill['files']
        if (not isinstance(files, list) or not all(isinstance(f, str) for f in files)
                or len(files) != len(set(files))
                or not {'SKILL.md', 'evals/scenarios.json'}.issubset(files)):
            raise ValueError('invalid skill resources')
        resource_count += len(files)
        if resource_count > MAX_RESOURCES:
            raise ValueError('too many resources')
        bundle = {}
        for relative in files:
            safe_path(root, relative)
            bundle[relative] = source(f'harness/skills/{name}/{relative}')
        skill_metadata(bundle['SKILL.md'].decode(), name)
        for relative, data in bundle.items():
            if not relative.endswith('.md'):
                continue
            for link in re.findall(r'\]\(([^)]+)\)', data.decode()):
                if link.startswith('#') or re.match(r'https?://', link):
                    continue
                target = posixpath.normpath(posixpath.join(posixpath.dirname(relative), link.split('#')[0]))
                if target not in bundle:
                    raise ValueError('missing or escaped skill link')
        scenarios = json.loads(bundle['evals/scenarios.json'])
        record(scenarios, ('skill', 'positive', 'negative'))
        if scenarios['skill'] != name:
            raise ValueError('wrong scenario identity')
        for key, minimum in (('positive', 8), ('negative', 2)):
            cases = scenarios[key]
            if (not isinstance(cases, list) or not all(isinstance(c, str) and c.strip() for c in cases)
                    or len(cases) < minimum or len(cases) != len(set(cases))):
                raise ValueError('invalid scenario collection')
        if set(scenarios['positive']) & set(scenarios['negative']):
            raise ValueError('contradictory scenarios')
        canonical = root / 'harness/skills' / name
        actual = set()
        for path in canonical.rglob('*'):
            if path.is_symlink():
                raise ValueError('symlink refused')
            if path.is_file():
                actual.add(path.relative_to(canonical).as_posix())
        if actual != set(bundle):
            raise ValueError('undeclared skill resource')
        for host in ('.claude', '.agents'):
            outputs.update({f'{host}/skills/{name}/{p}': data for p, data in bundle.items()})

    for agent in manifest['agents']:
        record(agent, ('name', 'description', 'writable', 'skills'))
        name, description, writable, skills = (agent[k] for k in ('name', 'description', 'writable', 'skills'))
        if (not isinstance(description, str) or not description.strip() or type(writable) is not bool
                or not isinstance(skills, list) or not skills
                or not all(isinstance(s, str) and s in skill_names for s in skills)
                or len(skills) != len(set(skills))):
            raise ValueError('invalid agent fields or skill reference')
        if name == 'git-ai-rust-reviewer' and writable:
            raise ValueError('pilot reviewer must remain read-only')
        body = source(f'harness/agents/{name}.md').decode()
        for host, extension in (('.claude', 'md'), ('.codex', 'toml')):
            skill_host = '.claude' if host == '.claude' else '.agents'
            instruction = (body + '\nBefore acting, read AGENTS.md and CONTRIBUTING.md in the target checkout.\n'
                           + 'Load the required procedure before its task:\n'
                           + ''.join(f'- {skill_host}/skills/{s}/SKILL.md\n' for s in skills)
                           + 'If unavailable, report UNKNOWN. Loading a procedure grants no additional authority.\n')
            if host == '.claude':
                tools = 'Read, Glob, Grep, Skill' + (', Bash, Edit, Write' if writable else '')
                data = (f'---\nname: {name}\ndescription: {json.dumps(description)}\n'
                        f'tools: {tools}\nmodel: inherit\n---\n'
                        f'<!-- Generated from harness/agents/{name}.md. -->\n{instruction}')
            else:
                if not writable:
                    instruction += ('Use this reviewer only in a read-only parent session. '
                                    'If the parent permits writes or its policy is unknown, '
                                    'return UNKNOWN and ask the coordinator for a separate read-only session.\n')
                data = ('# Generated by scripts/sync-ai.py.\n'
                        f'name = {json.dumps(name)}\ndescription = {json.dumps(description)}\n'
                        f'developer_instructions = {json.dumps(instruction)}\n')
                tomllib.loads(data)
            outputs[f'{host}/agents/{name}.{extension}'] = data.encode()
    outputs['.codex/config.toml'] = (
        '# Generated project roles. Models inherit; host authority is unchanged.\n'
        '[agents]\nenabled = true\nmax_concurrent_threads_per_session = 3\n'
        + ''.join('\n[agents.' + agent['name'] + ']\n'
                  + 'description = ' + json.dumps(agent['description']) + '\n'
                  + 'config_file = "agents/' + agent['name'] + '.toml"\n'
                  for agent in manifest['agents'])).encode()
    inventory = {'version': 1, 'sources': sources,
                 'files': {p: digest(data) for p, data in sorted(outputs.items())}}
    outputs[INVENTORY] = (json.dumps(inventory, indent=2, sort_keys=True) + '\n').encode()
    return outputs


def synchronize(root, write):
    if root.is_symlink() or not root.is_dir():
        raise ValueError('root must be a regular directory')
    outputs = expected_outputs(root)
    paths = {p: safe_path(root, p) for p in outputs}
    inventory = paths[INVENTORY]
    previous = json.loads(read_file(root, INVENTORY)) if inventory.exists() else {'version': 1, 'sources': {}, 'files': {}}
    record(previous, ('version', 'sources', 'files'))
    if previous['version'] != 1 or not isinstance(previous['files'], dict):
        raise ValueError('invalid inventory')
    if set(previous['files']) - (set(outputs) - {INVENTORY}):
        raise ValueError('obsolete owned output; reconcile explicitly')
    for relative, expected_hash in previous['files'].items():
        if not isinstance(expected_hash, str) or not re.fullmatch('[0-9a-f]{64}', expected_hash):
            raise ValueError('invalid inventory digest')
        if not paths[relative].exists() or digest(read_file(root, relative)) != expected_hash:
            raise ValueError('changed or missing generated preimage')
    for relative, path in paths.items():
        if relative != INVENTORY and path.exists() and relative not in previous['files']:
            raise ValueError('foreign output collision')
    changed = [p for p, data in outputs.items() if not paths[p].exists() or read_file(root, p) != data]
    if not write and changed:
        raise ValueError('generated configuration drift')
    if write:
        # Operator must exclude concurrent writers. All preimages were checked first.
        for relative in changed:
            path = paths[relative]
            path.parent.mkdir(parents=True, exist_ok=True)
            fd, temporary = tempfile.mkstemp(prefix='.harness-', dir=path.parent)
            try:
                with os.fdopen(fd, 'wb') as stream:
                    stream.write(outputs[relative])
                os.replace(temporary, path)
            finally:
                if os.path.exists(temporary):
                    os.unlink(temporary)
    print(f'{len(outputs)} managed files; {len(changed)} changed; native activation UNKNOWN')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, default=Path(__file__).absolute().parents[1])
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--check', action='store_true')
    mode.add_argument('--write', action='store_true')
    args = parser.parse_args()
    try:
        synchronize(args.root.absolute(), args.write)
    except (OSError, ValueError, TypeError, KeyError) as error:
        print(f'sync-ai: {type(error).__name__}: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
