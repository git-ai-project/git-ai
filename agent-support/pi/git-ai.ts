import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";
import { spawn } from "node:child_process";
import { lstatSync, readlinkSync, realpathSync, statSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { homedir } from "node:os";
import { dirname, join, parse, resolve } from "node:path";

const GIT_AI_BIN = '__GIT_AI_BINARY_PATH__';
// Optional user-owned override file. Managed installer never writes it.
const OVERRIDE_CONFIG_PATH = join(homedir(), '.pi', 'agent', 'git-ai.override.json');

type CanonicalToolName = 'edit' | 'write' | 'replace' | 'rename' | 'bash';
type HookEventName = 'before_edit' | 'after_edit' | 'before_command' | 'after_command';

type ToolOverridePolicy = {
  kind: 'mutating';
  canonical: CanonicalToolName;
  filepath_fields: string[];
} | {
  kind: 'ignore';
};

type OverrideConfig = {
  version: 1;
  tools: Record<string, ToolOverridePolicy>;
};

const DEFAULT_TOOL_POLICIES: Record<string, ToolOverridePolicy> = {
  edit: {
    kind: 'mutating',
    canonical: 'edit',
    filepath_fields: ['path'],
  },
  write: {
    kind: 'mutating',
    canonical: 'write',
    filepath_fields: ['path'],
  },
};

function isCanonicalToolName(value: unknown): value is CanonicalToolName {
  return value === 'edit' || value === 'write' || value === 'replace' || value === 'rename' || value === 'bash';
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((entry) => typeof entry === 'string' && entry.trim().length > 0);
}

function normalizeToolPolicy(value: unknown): ToolOverridePolicy | undefined {
  if (typeof value !== 'object' || value === null) return undefined;
  const raw = value as Record<string, unknown>;

  if (raw.kind === 'ignore') {
    return { kind: 'ignore' };
  }

  if (
    raw.kind === 'mutating'
    && isCanonicalToolName(raw.canonical)
    && isStringArray(raw.filepath_fields)
  ) {
    return {
      kind: 'mutating',
      canonical: raw.canonical,
      filepath_fields: raw.filepath_fields,
    };
  }

  return undefined;
}

async function loadOverrideConfig(): Promise<OverrideConfig | undefined> {
  try {
    const raw = await readFile(OVERRIDE_CONFIG_PATH, 'utf8');
    const parsed = JSON.parse(raw);
    if (parsed?.version !== 1 || typeof parsed?.tools !== 'object' || parsed.tools === null) {
      return undefined;
    }

    const tools: Record<string, ToolOverridePolicy> = {};
    for (const [toolName, policy] of Object.entries(parsed.tools as Record<string, unknown>)) {
      if (typeof toolName !== 'string' || toolName.trim().length === 0) continue;
      const normalized = normalizeToolPolicy(policy);
      if (!normalized) continue;
      tools[toolName] = normalized;
    }

    return { version: 1, tools };
  } catch {
    return undefined;
  }
}

async function buildToolConfig() {
  const override = await loadOverrideConfig();
  const mergedPolicies = new Map<string, ToolOverridePolicy>(
    Object.entries({
      ...DEFAULT_TOOL_POLICIES,
      ...(override?.tools ?? {}),
    }),
  );

  return {
    toolPolicies: mergedPolicies,
  };
}

type MutatingCall = {
  toolNameRaw: string;
  toolName: CanonicalToolName;
  filepaths: string[];
};

type CheckpointPayload = {
  hook_event_name: HookEventName;
  session_id: string;
  session_path: string;
  cwd: string;
  model: string;
  tool_name: CanonicalToolName;
  tool_name_raw: string;
  tool_use_id?: string;
  will_edit_filepaths?: string[];
  edited_filepaths?: string[];
};

async function readSessionLines(sessionPath: string): Promise<string[]> {
  const content = await readFile(sessionPath, 'utf8');
  return content.split(/\r?\n/).filter((line) => line.trim().length > 0);
}

async function readSessionId(sessionPath: string): Promise<string | undefined> {
  const lines = await readSessionLines(sessionPath);
  const header = JSON.parse(lines[0] ?? '{}');
  if (header?.type === 'session' && typeof header.id === 'string' && header.id.trim().length > 0) {
    return header.id;
  }
  return undefined;
}

async function readLatestAssistantModel(sessionPath: string): Promise<string> {
  const lines = await readSessionLines(sessionPath);
  let latestModel = '';

  for (const line of lines) {
    const entry = JSON.parse(line);
    if (entry?.type !== 'message' || entry?.message?.role !== 'assistant') continue;
    const model = typeof entry.message.model === 'string' ? entry.message.model : '';
    if (model) latestModel = model;
  }

  return latestModel;
}

async function resolveSessionId(sessionPath: string, ctx: any): Promise<string | undefined> {
  const live = ctx?.sessionManager?.getSessionId?.();
  if (typeof live === 'string' && live.trim().length > 0) {
    return live;
  }
  return await readSessionId(sessionPath).catch(() => undefined);
}

async function resolveModel(sessionPath: string, ctx: any): Promise<string> {
  const live = ctx?.model?.id;
  if (typeof live === 'string' && live.trim().length > 0) {
    return live;
  }
  return await readLatestAssistantModel(sessionPath).catch(() => '');
}

const URI_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]+:/;
const HASHLINE_MARKERS = ['*** Begin Patch', '*** End Patch', '*** Abort'] as const;
const APPLY_PATCH_PREFIX = /^\*\*\*\s*(?:Update|Add|Delete)\s+File:\s*/i;

function isUnicodeWhitespace(ch: string): boolean {
  return /\p{White_Space}/u.test(ch);
}

function trimStartWhitespace(text: string): string {
  let start = 0;
  while (start < text.length && isUnicodeWhitespace(text[start])) {
    start += 1;
  }
  return start === 0 ? text : text.slice(start);
}

function trimEndWhitespace(text: string): string {
  let end = text.length;
  while (end > 0 && isUnicodeWhitespace(text[end - 1])) {
    end -= 1;
  }
  return end === text.length ? text : text.slice(0, end);
}

function trimWhitespace(text: string): string {
  return trimEndWhitespace(trimStartWhitespace(text));
}

function resolveFileUrl(urlText: string): string | undefined {
  const rest = urlText.slice('file://'.length);
  let rawPath: string;
  if (rest.startsWith('/')) {
    rawPath = rest;
  } else if (/^localhost\//i.test(rest)) {
    rawPath = rest.slice('localhost'.length);
  } else {
    // Reject remote authorities (including Windows UNC hosts) cross-platform.
    return undefined;
  }
  if (rawPath.startsWith('//')) {
    // Reject file:////server/share (UNC path on Windows).
    return undefined;
  }

  let decoded: string;
  try {
    decoded = decodeURIComponent(rawPath);
  } catch {
    return undefined;
  }
  if (/^[/\\]{2}/.test(decoded)) {
    return undefined;
  }
  if (process.platform === 'win32' && /^\/[a-zA-Z]:/.test(decoded)) {
    decoded = decoded.slice(1);
  }
  return resolve(decoded);
}

function resolveAbsolutePath(cwd: string, pathValue: string): string | undefined {
  if (process.platform === 'win32' && /^[a-zA-Z]:[/\\]/.test(pathValue)) {
    return resolve(pathValue);
  }
  if (URI_SCHEME_RE.test(pathValue)) {
    return /^file:\/\//i.test(pathValue) ? resolveFileUrl(pathValue) : undefined;
  }
  if (pathValue === '~') return homedir();
  if (pathValue.startsWith('~/') || pathValue.startsWith('~\\')) {
    return join(homedir(), pathValue.slice(2));
  }
  return resolve(cwd, pathValue);
}

function normalizeFilepaths(cwd: string, rawPaths: unknown[]): string[] {
  const unique = new Set<string>();
  for (const rawPath of rawPaths) {
    if (typeof rawPath !== 'string' || trimWhitespace(rawPath).length === 0) continue;
    const resolved = resolveAbsolutePath(cwd, rawPath);
    if (resolved) unique.add(resolved);
  }
  return [...unique];
}

function unwrapEnvelopeMarkers(line: string): { line: string; sawBegin: boolean } {
  let rest = line;
  let sawBegin = false;
  while (rest.startsWith('[')) {
    const inner = trimStartWhitespace(rest.slice(1));
    const marker = HASHLINE_MARKERS.find((value) => inner.startsWith(value));
    if (!marker) break;
    if (marker === '*** Begin Patch') sawBegin = true;
    let tail = trimStartWhitespace(inner.slice(marker.length));
    if (tail.startsWith(']')) tail = trimStartWhitespace(tail.slice(1));
    if (!tail) return { line: marker, sawBegin };
    rest = tail;
  }
  return { line: rest, sawBegin };
}

function unquoteHeaderPath(raw: string): string {
  if (
    raw.length >= 2
    && ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'")))
  ) {
    return raw.slice(1, -1);
  }
  return raw;
}

function unquoteMoveOperand(raw: string): string | undefined {
  if (
    raw.length >= 2
    && ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'")))
  ) {
    return raw.slice(1, -1);
  }
  if (raw.startsWith('"') || raw.startsWith("'")) return undefined;
  return raw;
}

function hasOrphanBracket(path: string): boolean {
  let depth = 0;
  for (const ch of path) {
    if (ch === '[') {
      depth += 1;
    } else if (ch === ']') {
      if (depth === 0) return true;
      depth -= 1;
    }
  }
  return false;
}

const MAX_PATCH_IDENTITY_PROBES = 4000;
const PATH_COMPONENT_SEP_RE = process.platform === 'win32' ? /[/\\]+/ : /\/+/;

function canonicalFileIdentity(filePath: string): string | undefined {
  // 1. Existing target (follows symlinks): match hard links by dev+ino.
  try {
    const st = statSync(filePath, { bigint: true });
    if (st.ino !== 0n && (process.platform !== 'win32' || st.dev !== 0n)) {
      return `ino:${st.dev}:${st.ino}`;
    }
    if (st.nlink > 1n) {
      // Multi-link file without reliable volume/file identity: fail closed.
      return undefined;
    }
    const real = realpathSync.native(filePath);
    return process.platform === 'darwin' || process.platform === 'win32'
      ? `path:${real.toLowerCase()}`
      : `path:${real}`;
  } catch (error: any) {
    if (error?.code !== 'ENOENT' && error?.code !== 'ENOTDIR') {
      return undefined;
    }
  }

  // 2. Missing target: walk component-by-component from root to follow symlinks
  //    (leaf or parent, including targets with intervening symlinks before `..`)
  //    under a bounded symlink hop limit.
  const initialRoot = parse(filePath).root;
  if (!initialRoot) return undefined;
  const remaining = filePath
    .slice(initialRoot.length)
    .split(PATH_COMPONENT_SEP_RE)
    .filter(Boolean)
    .reverse();
  let resolved = initialRoot;
  const missingTail: string[] = [];
  let hops = 0;

  while (remaining.length > 0) {
    const part = remaining.pop()!;
    if (part === '.') continue;
    if (part === '..') {
      if (missingTail.length > 0) {
        // `missing/..` cannot be resolved reliably; fail closed.
        return undefined;
      }
      resolved = dirname(resolved);
      continue;
    }
    if (missingTail.length > 0) {
      missingTail.push(part);
      continue;
    }

    const next = join(resolved, part);
    try {
      const lst = lstatSync(next);
      if (lst.isSymbolicLink()) {
        hops += 1;
        if (hops > 32) return undefined;
        const target = readlinkSync(next);
        if (process.platform === 'win32' && /^\\\\/.test(target)) {
          return undefined;
        }
        const targetRoot = parse(target).root;
        const targetParts = target
          .slice(targetRoot.length)
          .split(PATH_COMPONENT_SEP_RE)
          .filter(Boolean);
        if (targetRoot) {
          resolved = targetRoot === '\\' && /^[a-zA-Z]:/.test(resolved)
            ? parse(resolved).root
            : targetRoot;
        }
        for (let i = targetParts.length - 1; i >= 0; i -= 1) {
          remaining.push(targetParts[i]);
        }
        continue;
      }
      resolved = next;
    } catch (error: any) {
      if (error?.code === 'ENOENT' || error?.code === 'ENOTDIR') {
        missingTail.push(part);
        continue;
      }
      return undefined;
    }
  }

  if (missingTail.length === 0) {
    // Initial statSync failed with ENOENT/ENOTDIR yet all components existed (race): fail closed.
    return undefined;
  }

  try {
    const canonicalBase = realpathSync.native(resolved);
    const joined = join(canonicalBase, ...missingTail);
    return process.platform === 'darwin' || process.platform === 'win32'
      ? `path:${joined.toLowerCase()}`
      : `path:${joined}`;
  } catch {
    return undefined;
  }
}

type ParsedHeader = {
  path: string | undefined;
  tagged: boolean;
};

function parseSectionHeader(cwd: string, line: string): ParsedHeader | undefined {
  if (!line.startsWith('[') || !line.endsWith(']')) return undefined;
  const body = line.slice(1, -1);
  const separator = body.lastIndexOf('#');
  if (separator > 0) {
    const tag = trimWhitespace(body.slice(separator + 1));
    const rawHeaderPath = body.slice(0, separator);
    if (/^[0-9a-fA-F]{4}$/.test(tag)) {
      if (hasOrphanBracket(rawHeaderPath)) return undefined;
      const cleaned = trimWhitespace(
        unquoteHeaderPath(trimWhitespace(rawHeaderPath)).replace(APPLY_PATCH_PREFIX, ''),
      );
      if (!cleaned) return undefined;
      return { path: resolveAbsolutePath(cwd, cleaned), tagged: true };
    }
  }
  if (body.includes('#') || hasOrphanBracket(body)) return undefined;
  const cleaned = trimWhitespace(
    unquoteHeaderPath(trimWhitespace(body)).replace(APPLY_PATCH_PREFIX, ''),
  );
  if (!cleaned) return undefined;
  return { path: resolveAbsolutePath(cwd, cleaned), tagged: false };
}

type PatchExtraction = {
  recognized: boolean;
  filepaths: string[];
  excludedMoveIdentities: Set<string>;
  vetoAll: boolean;
};

function extractPatchResult(
  cwd: string,
  input: unknown,
  extraProbeCount = 0,
): PatchExtraction {
  const empty: PatchExtraction = {
    recognized: false,
    filepaths: [],
    excludedMoveIdentities: new Set(),
    vetoAll: false,
  };
  const patch = typeof input === 'string'
    ? input
    : input !== null && typeof input === 'object' && 'input' in input
      ? (input as { input?: unknown }).input
      : undefined;
  if (typeof patch !== 'string') return empty;

  type RawSection = {
    path: string | undefined;
    tagged: boolean;
    hasBody: boolean;
    hasMove: boolean;
    moveTargets: string[];
    unresolvedMove: boolean;
  };

  const rawSections: RawSection[] = [];
  let current: RawSection | undefined;
  let sawFirstNonBlank = false;
  let sawBeginPatch = false;
  let hasTaggedHeader = false;

  for (let start = patch.charCodeAt(0) === 0xFEFF ? 1 : 0; start < patch.length;) {
    const end = patch.indexOf('\n', start);
    const lineEnd = end < 0 ? patch.length : end;
    const isPlusRow = start < lineEnd && patch.charCodeAt(start) === 0x2B;
    if (isPlusRow) {
      if (!sawFirstNonBlank) return empty;
      if (current) current.hasBody = true;
      start = end < 0 ? patch.length : end + 1;
      continue;
    }

    const originalLine = trimEndWhitespace(patch.slice(start, lineEnd));
    start = end < 0 ? patch.length : end + 1;
    if (originalLine.length === 0) continue;

    const unwrapped = unwrapEnvelopeMarkers(originalLine);
    const envelopeLine = unwrapped.line;
    if (unwrapped.sawBegin) sawBeginPatch = true;
    if (!sawFirstNonBlank) {
      sawFirstNonBlank = true;
      if (envelopeLine === '*** Begin Patch') {
        sawBeginPatch = true;
        continue;
      }
      const firstHeader = parseSectionHeader(cwd, envelopeLine);
      if (!firstHeader) return empty;
      if (firstHeader.tagged) hasTaggedHeader = true;
      current = {
        path: firstHeader.path,
        tagged: firstHeader.tagged,
        hasBody: false,
        hasMove: false,
        moveTargets: [],
        unresolvedMove: false,
      };
      rawSections.push(current);
      continue;
    }

    if (envelopeLine === '*** End Patch' || envelopeLine === '*** Abort') break;
    if (envelopeLine === '*** Begin Patch') {
      sawBeginPatch = true;
      continue;
    }

    const header = parseSectionHeader(cwd, envelopeLine);
    if (header) {
      if (header.tagged) hasTaggedHeader = true;
      current = {
        path: header.path,
        tagged: header.tagged,
        hasBody: false,
        hasMove: false,
        moveTargets: [],
        unresolvedMove: false,
      };
      rawSections.push(current);
      continue;
    }

    if (!current) continue;
    current.hasBody = true;

    // Inspect body operations on the original row (not envelope-unwrapped).
    const trimmedOp = trimStartWhitespace(originalLine);
    if (
      trimmedOp.startsWith('MV')
      && (trimmedOp.length === 2 || trimmedOp[2] === ':' || isUnicodeWhitespace(trimmedOp[2]))
    ) {
      current.hasMove = true;
      const operandRaw = trimStartWhitespace(trimmedOp.slice(2));
      const candidates = operandRaw.startsWith(':')
        ? process.platform === 'win32'
          ? [trimStartWhitespace(operandRaw.slice(1))]
          : [operandRaw, trimStartWhitespace(operandRaw.slice(1))]
        : [operandRaw];
      let resolvedAny = false;
      for (const candidate of candidates) {
        if (!candidate) {
          current.unresolvedMove = true;
          continue;
        }
        const unquoted = unquoteMoveOperand(candidate);
        const cleaned = unquoted
          ? trimWhitespace(unquoted.replace(APPLY_PATCH_PREFIX, ''))
          : undefined;
        const dest = cleaned ? resolveAbsolutePath(cwd, cleaned) : undefined;
        if (dest) {
          current.moveTargets.push(dest);
          resolvedAny = true;
        } else {
          current.unresolvedMove = true;
        }
      }
      if (!resolvedAny) {
        current.unresolvedMove = true;
      }
    }
  }

  const recognized = sawBeginPatch || hasTaggedHeader;
  if (!recognized) return empty;

  type CoalescedSection = {
    path: string;
    tagged: boolean;
    hasMove: boolean;
    moveTargets: string[];
    unresolvedMove: boolean;
  };
  const coalesced = new Map<string, CoalescedSection>();
  let vetoAll = false;

  for (const section of rawSections) {
    if (!section.hasBody) continue;
    if (!section.path) {
      if (section.hasMove || section.unresolvedMove) vetoAll = true;
      continue;
    }
    let group = coalesced.get(section.path);
    if (!group) {
      group = {
        path: section.path,
        tagged: false,
        hasMove: false,
        moveTargets: [],
        unresolvedMove: false,
      };
      coalesced.set(section.path, group);
    }
    group.tagged ||= section.tagged;
    group.hasMove ||= section.hasMove;
    group.unresolvedMove ||= section.unresolvedMove;
    for (const target of section.moveTargets) {
      group.moveTargets.push(target);
    }
  }

  let hasAnyMove = false;
  let plannedProbes = 0;
  for (const group of coalesced.values()) {
    if (group.hasMove) {
      hasAnyMove = true;
      plannedProbes += 1 + group.moveTargets.length;
    } else if (group.tagged) {
      plannedProbes += 1;
    }
  }
  if (hasAnyMove && plannedProbes + extraProbeCount > MAX_PATCH_IDENTITY_PROBES) {
    vetoAll = true;
  }

  const excludedMoveIdentities = new Set<string>();
  if (!vetoAll) {
    for (const group of coalesced.values()) {
      if (!group.hasMove) continue;
      if (group.unresolvedMove) {
        vetoAll = true;
        break;
      }
      const srcId = canonicalFileIdentity(group.path);
      if (!srcId) {
        vetoAll = true;
        break;
      }
      excludedMoveIdentities.add(srcId);
      for (const target of group.moveTargets) {
        const targetId = canonicalFileIdentity(target);
        if (!targetId) {
          vetoAll = true;
          break;
        }
        excludedMoveIdentities.add(targetId);
      }
      if (vetoAll) break;
    }
  }

  if (vetoAll) {
    return {
      recognized,
      filepaths: [],
      excludedMoveIdentities,
      vetoAll: true,
    };
  }

  const filepaths: string[] = [];
  for (const group of coalesced.values()) {
    if (!group.tagged || group.hasMove) continue;
    if (excludedMoveIdentities.size > 0) {
      const id = canonicalFileIdentity(group.path);
      if (!id || excludedMoveIdentities.has(id)) continue;
    }
    filepaths.push(group.path);
  }
  return {
    recognized,
    filepaths,
    excludedMoveIdentities,
    vetoAll: false,
  };
}

// Extract edited file paths from OMP/Pi hashline patch payloads.
// Sections performing whole-file `MV` (and their destinations) are omitted
// fail-closed so moved human edits are not misattributed to Pi.
export function extractPatchFilepaths(cwd: string, input: unknown): string[] {
  return extractPatchResult(cwd, input).filepaths;
}

function extractDirectFilepaths(
  input: any,
  filepathFields: string[],
): string[] {
  const rawPaths: string[] = [];

  for (const field of filepathFields) {
    const value = input?.[field];
    if (typeof value === 'string') {
      rawPaths.push(value);
      continue;
    }
    if (Array.isArray(value)) {
      for (const entry of value) {
        if (typeof entry === 'string') rawPaths.push(entry);
      }
    }
  }

  return rawPaths;
}

function toMutatingCall(
  cwd: string,
  toolNameRaw: string,
  input: unknown,
  policy: ToolOverridePolicy,
): MutatingCall | undefined {
  if (policy.kind !== 'mutating') return undefined;

  const directPaths = normalizeFilepaths(
    cwd,
    extractDirectFilepaths(input as any, policy.filepath_fields),
  );

  if (policy.canonical === 'edit') {
    const patch = extractPatchResult(cwd, input, directPaths.length);
    if (patch.recognized) {
      if (patch.vetoAll) return undefined;
      const combined = new Set<string>();
      for (const directPath of directPaths) {
        if (patch.excludedMoveIdentities.size > 0) {
          const id = canonicalFileIdentity(directPath);
          if (!id || patch.excludedMoveIdentities.has(id)) continue;
        }
        combined.add(directPath);
      }
      for (const patchPath of patch.filepaths) {
        combined.add(patchPath);
      }
      const filepaths = [...combined];
      return filepaths.length > 0 ? { toolNameRaw, toolName: policy.canonical, filepaths } : undefined;
    }
  }

  if (directPaths.length === 0) return undefined;
  return { toolNameRaw, toolName: policy.canonical, filepaths: directPaths };
}

function extractMutatingCalls(
  cwd: string,
  toolNameRaw: string,
  input: unknown,
  toolConfig: {
    toolPolicies: Map<string, ToolOverridePolicy>;
  },
): MutatingCall[] {
  const policy = toolConfig.toolPolicies.get(toolNameRaw);
  if (!policy || policy.kind !== 'mutating') {
    return [];
  }

  const direct = toMutatingCall(
    cwd,
    toolNameRaw,
    input,
    policy,
  );
  return direct ? [direct] : [];
}

async function runCheckpoint(payload: CheckpointPayload): Promise<boolean> {
  return await new Promise<boolean>((resolvePromise) => {
    let settled = false;
    const settle = (ok: boolean) => {
      if (!settled) {
        settled = true;
        resolvePromise(ok);
      }
    };

    const child = spawn(GIT_AI_BIN, ['checkpoint', 'pi', '--hook-input', 'stdin'], {
      stdio: ['pipe', 'ignore', 'ignore'],
    });

    child.on('error', () => settle(false));
    child.stdin.on('error', () => settle(false));
    child.on('close', (code) => settle(code === 0));
    child.stdin.end(JSON.stringify(payload));
  });
}

async function runBeforeEditCheckpoint(payload: CheckpointPayload): Promise<string[]> {
  return await new Promise<string[]>((resolvePromise) => {
    let settled = false;
    const settle = (paths: string[]) => {
      if (!settled) {
        settled = true;
        resolvePromise(paths);
      }
    };

    const child = spawn(GIT_AI_BIN, ['checkpoint', 'pi', '--hook-input', 'stdin'], {
      stdio: ['pipe', 'pipe', 'ignore'],
      env: { ...process.env, GIT_AI_CHECKPOINT_RECEIPT: '1' },
    });

    let stdout = '';
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', (chunk: string) => {
      stdout += chunk;
    });

    child.on('error', () => settle([]));
    child.stdin.on('error', () => settle([]));
    child.on('close', (code) => {
      if (code !== 0) {
        settle([]);
        return;
      }
      for (const line of stdout.split(/\r?\n/)) {
        if (!line.startsWith('checkpoint_captured_paths=')) continue;
        try {
          const parsed = JSON.parse(line.slice('checkpoint_captured_paths='.length));
          if (Array.isArray(parsed)) {
            settle(parsed.filter((entry): entry is string => typeof entry === 'string'));
            return;
          }
        } catch {
          settle([]);
          return;
        }
      }
      settle([]);
    });
    child.stdin.end(JSON.stringify(payload));
  });
}

export default function (pi: ExtensionAPI) {
  const pendingCalls = new Map<string, MutatingCall[]>();
  const pendingBashCalls = new Set<string>();
  const toolConfigPromise = buildToolConfig();

  pi.on('tool_call', async (event, ctx) => {
    const sessionPath = ctx.sessionManager.getSessionFile();
    if (!sessionPath) return;

    const toolConfig = await toolConfigPromise;

    // Bash tool path — snapshot system handles filesystem diffing
    if (event.toolName === 'bash') {
      if (toolConfig.toolPolicies.get(event.toolName)?.kind === 'ignore') return;
      const sessionId = await resolveSessionId(sessionPath, ctx);
      if (!sessionId) return;
      const model = await resolveModel(sessionPath, ctx);
      const ok = await runCheckpoint({
        hook_event_name: 'before_command',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: ctx.cwd,
        model,
        tool_name: 'bash',
        tool_name_raw: event.toolName,
        tool_use_id: event.toolCallId,
      });
      if (ok) pendingBashCalls.add(event.toolCallId);
      return;
    }

    // File-edit tool path
    const mutatingCalls = extractMutatingCalls(
      ctx.cwd,
      event.toolName,
      event.input,
      toolConfig,
    );
    if (mutatingCalls.length === 0) return;

    const sessionId = await resolveSessionId(sessionPath, ctx);
    if (!sessionId) return;

    const model = await resolveModel(sessionPath, ctx);
    const acceptedCalls: MutatingCall[] = [];

    for (const call of mutatingCalls) {
      const capturedPaths = await runBeforeEditCheckpoint({
        hook_event_name: 'before_edit',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: ctx.cwd,
        model,
        tool_name: call.toolName,
        tool_name_raw: call.toolNameRaw,
        tool_use_id: event.toolCallId,
        will_edit_filepaths: call.filepaths,
      });
      if (capturedPaths.length > 0) {
        const capturedSet = new Set(capturedPaths);
        const orderedCaptured = call.filepaths.filter((filepath) => capturedSet.has(filepath));
        if (orderedCaptured.length > 0) {
          acceptedCalls.push({ ...call, filepaths: orderedCaptured });
        }
      }
    }
    if (acceptedCalls.length > 0) {
      pendingCalls.set(event.toolCallId, acceptedCalls);
    } else {
      pendingCalls.delete(event.toolCallId);
    }
  });

  pi.on('tool_result', async (event, ctx) => {
    // Bash tool result path
    if (pendingBashCalls.has(event.toolCallId)) {
      pendingBashCalls.delete(event.toolCallId);
      if (event.isError) return;
      const sessionPath = ctx.sessionManager.getSessionFile();
      if (!sessionPath) return;
      const sessionId = await resolveSessionId(sessionPath, ctx);
      if (!sessionId) return;
      const model = await resolveModel(sessionPath, ctx);
      await runCheckpoint({
        hook_event_name: 'after_command',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: ctx.cwd,
        model,
        tool_name: 'bash',
        tool_name_raw: 'bash',
        tool_use_id: event.toolCallId,
      });
      return;
    }

    // File-edit tool result path
    if (event.isError) {
      pendingCalls.delete(event.toolCallId);
      return;
    }

    const mutatingCalls = pendingCalls.get(event.toolCallId) ?? [];
    pendingCalls.delete(event.toolCallId);
    if (mutatingCalls.length === 0) return;

    const sessionPath = ctx.sessionManager.getSessionFile();
    if (!sessionPath) return;

    const sessionId = await resolveSessionId(sessionPath, ctx);
    if (!sessionId) return;

    const model = await resolveModel(sessionPath, ctx);

    for (const call of mutatingCalls) {
      await runCheckpoint({
        hook_event_name: 'after_edit',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: ctx.cwd,
        model,
        tool_name: call.toolName,
        tool_name_raw: call.toolNameRaw,
        tool_use_id: event.toolCallId,
        edited_filepaths: call.filepaths,
      });
    }
  });
}
