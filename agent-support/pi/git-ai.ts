import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";
import { spawn } from "node:child_process";
import { lstatSync, realpathSync, statSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, dirname, isAbsolute, join, relative, resolve } from "node:path";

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
  const overrideTools = override?.tools ?? {};
  const mergedPolicies = new Map<string, ToolOverridePolicy>(
    Object.entries({
      ...DEFAULT_TOOL_POLICIES,
      ...overrideTools,
    }),
  );

  return {
    toolPolicies: mergedPolicies,
    useBuiltinHashline: !Object.prototype.hasOwnProperty.call(overrideTools, 'edit'),
  };
}

type WorktreeEntry = { original: string; resolved: string; repoRoot: string };
type MutatingCall = { toolNameRaw: string; toolName: CanonicalToolName; cwd: string; entries: WorktreeEntry[]; filepaths: string[] };
type PendingBashCall = { sessionId: string; sessionPath: string; cwd: string; model: string };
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
  dirty_files?: Record<string, string>;
};

// --- Session & Model Resolution ---

async function readSessionLines(sessionPath: string): Promise<string[]> {
  return (await readFile(sessionPath, 'utf8')).split(/\r?\n/).filter((line) => line.trim().length > 0);
}

async function readSessionId(sessionPath: string): Promise<string | undefined> {
  const header = JSON.parse((await readSessionLines(sessionPath))[0] ?? '{}');
  return header?.type === 'session' && typeof header.id === 'string' && header.id.trim() ? header.id : undefined;
}

function assistantMessageModel(entry: any): string | undefined {
  if (entry?.type !== 'message' || entry?.message?.role !== 'assistant') return undefined;
  const model = typeof entry.message.model === 'string' ? entry.message.model.trim() : '';
  return model || undefined;
}

function assistantMessageModelForToolCall(entry: any, toolCallId: string): string | undefined {
  const model = assistantMessageModel(entry);
  if (!model || !Array.isArray(entry.message.content)) return undefined;
  for (const block of entry.message.content) {
    if (block && typeof block === 'object' && (block.type === 'toolCall' || block.type === 'tool_use') && block.id === toolCallId) {
      return model;
    }
  }
  return undefined;
}

async function readSessionModels(sessionPath: string, toolCallId?: string): Promise<{ toolCallModel?: string; latestModel: string }> {
  const lines = await readSessionLines(sessionPath);
  let latestModel = '';
  let toolCallModel: string | undefined;
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    let entry: any;
    try {
      entry = JSON.parse(lines[i]);
    } catch {
      continue;
    }
    const model = assistantMessageModel(entry);
    if (!model) continue;
    if (!latestModel) latestModel = model;
    if (toolCallId && !toolCallModel) toolCallModel = assistantMessageModelForToolCall(entry, toolCallId);
    if (latestModel && (!toolCallId || toolCallModel)) break;
  }
  return { toolCallModel, latestModel };
}

async function resolveSessionId(sessionPath: string, ctx: any): Promise<string | undefined> {
  const live = ctx?.sessionManager?.getSessionId?.();
  if (typeof live === 'string' && live.trim()) return live;
  return await readSessionId(sessionPath).catch(() => undefined);
}

async function resolveModel(sessionPath: string, ctx: any, toolCallId?: string): Promise<string> {
  let hasLiveEntries = false;
  if (toolCallId) {
    for (const getEntries of [() => ctx?.sessionManager?.getBranch?.(), () => ctx?.sessionManager?.getEntries?.()]) {
      let liveEntries: unknown;
      try {
        liveEntries = getEntries();
      } catch {
        continue;
      }
      if (!Array.isArray(liveEntries)) continue;
      hasLiveEntries = true;
      for (let i = liveEntries.length - 1; i >= 0; i -= 1) {
        const match = assistantMessageModelForToolCall(liveEntries[i], toolCallId);
        if (match) return match;
      }
    }
  }
  const liveModel = typeof ctx?.model?.id === 'string' ? ctx.model.id.trim() : '';
  if (hasLiveEntries && liveModel) return liveModel;
  const sessionModels = await readSessionModels(sessionPath, toolCallId).catch(() => ({ toolCallModel: undefined, latestModel: '' }));
  return sessionModels.toolCallModel || liveModel || sessionModels.latestModel;
}

// --- OMP/Pi Hashline Patch Parser ---

type ParsedHeader = { path: string; tagged: boolean; hasImplicitBody?: boolean };
type PatchExtraction = { recognized: boolean; filepaths: string[]; registerPastePaths: string[] };

const LABELED_HEADER_RE = /^\*\*\*\s*(Update|Add|Delete)\s+File:\s*(.+)$/i;
const BRACKET_LABEL_RE = /^(?:\*\*\*\s*)?(Update|Add|Delete)\s+File:\s*(.+)$/i;
const PATCH_PREFIX_RE = /^[@:](?:[/\\]|\.\.?[/\\]|~(?:$|[/\\]))/;

function resolvePath(cwd: string, pathValue: string): string {
  return resolve(cwd, pathValue);
}

function resolvePatchPath(cwd: string, pathValue: string): string {
  let normalized = PATCH_PREFIX_RE.test(pathValue) ? pathValue.slice(1) : pathValue;
  if (normalized === '~') {
    normalized = homedir();
  } else if (normalized.startsWith('~/') || normalized.startsWith('~\\')) {
    normalized = join(homedir(), normalized.slice(2));
  }
  return resolve(cwd, normalized);
}

function unquotePath(raw: string): string {
  return raw.length >= 2 && raw.startsWith('"') && raw.endsWith('"')
    ? raw.slice(1, -1).replace(/\\(["\\])/g, '$1')
    : raw;
}

function isPlaceholderTag(tag: string): boolean {
  return tag.length === 0 || tag.toUpperCase() === 'AUTO';
}

function findClosingQuote(text: string): number {
  for (let i = 1, escaped = false; i < text.length; i += 1) {
    if (escaped) escaped = false;
    else if (text[i] === '\\') escaped = true;
    else if (text[i] === '"') return i;
  }
  return -1;
}

function makeTaggedHeader(
  cwd: string,
  rawPath: string,
  tag: string | undefined,
  hasImplicitBody?: boolean,
): ParsedHeader | undefined {
  if (!rawPath) return undefined;
  if (tag !== undefined && /[\s[\]]/.test(tag)) return undefined;
  return {
    path: resolvePatchPath(cwd, rawPath),
    tagged: tag !== undefined && !isPlaceholderTag(tag),
    ...(hasImplicitBody ? { hasImplicitBody } : {}),
  };
}

function parseSectionHeader(cwd: string, line: string): ParsedHeader | undefined {
  const trimmed = line.trim();
  const labeled = LABELED_HEADER_RE.exec(trimmed);
  if (labeled) {
    const raw = unquotePath(labeled[2].trim());
    return raw
      ? { path: resolvePatchPath(cwd, raw), tagged: true, hasImplicitBody: labeled[1].toLowerCase() === 'delete' }
      : undefined;
  }
  if (!trimmed.startsWith('[') || !trimmed.endsWith(']')) return undefined;
  let inner = trimmed.slice(1, -1).trim();
  const bracketLabel = BRACKET_LABEL_RE.exec(inner);
  const hasImplicitBody = bracketLabel ? bracketLabel[1].toLowerCase() === 'delete' : false;
  if (bracketLabel) inner = bracketLabel[2].trim();
  if (!inner) return undefined;

  if (inner.startsWith('"')) {
    const closeIdx = findClosingQuote(inner);
    if (closeIdx < 0) return undefined;
    const rawPath = unquotePath(inner.slice(0, closeIdx + 1));
    const rest = inner.slice(closeIdx + 1).trim();
    if (!rest) return makeTaggedHeader(cwd, rawPath, undefined, hasImplicitBody);
    return rest.startsWith('#') ? makeTaggedHeader(cwd, rawPath, rest.slice(1), hasImplicitBody) : undefined;
  }

  const lastHash = inner.lastIndexOf('#');
  if (lastHash < 0) return makeTaggedHeader(cwd, inner, undefined, hasImplicitBody);
  return makeTaggedHeader(cwd, inner.slice(0, lastHash).trim(), inner.slice(lastHash + 1), hasImplicitBody);
}

function unwrapEnvelopeLine(rawLine: string): { marker?: 'begin' | 'end'; rest: string } {
  const rightTrimmed = rawLine.trimEnd();
  if (rightTrimmed === '*** Begin Patch') return { marker: 'begin', rest: '' };
  if (rightTrimmed === '*** End Patch' || rightTrimmed === '*** Abort') return { marker: 'end', rest: '' };
  const trimmed = rawLine.trim();
  if (/^\[\s*\*\*\*\s*Begin Patch\s*\]$/.test(trimmed)) return { marker: 'begin', rest: '' };
  if (/^\[\s*\*\*\*\s*(?:End Patch|Abort)\s*\]$/.test(trimmed)) return { marker: 'end', rest: '' };
  const beginPrefix = /^\[\s*\*\*\*\s*Begin Patch\s*\]\s+(.+)$/.exec(trimmed);
  if (beginPrefix) return { marker: 'begin', rest: beginPrefix[1].trim() };
  return { rest: trimmed };
}

function extractPatchResult(cwd: string, input: unknown): PatchExtraction {
  const empty: PatchExtraction = { recognized: false, filepaths: [], registerPastePaths: [] };
  const patch = typeof input === 'string'
    ? input
    : input !== null && typeof input === 'object'
      ? (input as { input?: unknown }).input ?? (input as { _input?: unknown })._input
      : undefined;
  if (typeof patch !== 'string') return empty;

  type RawSection = { path: string; tagged: boolean; hasBody: boolean; hasRegisterPaste: boolean };
  const sections: RawSection[] = [];
  let current: RawSection | undefined;
  let sawFirstNonBlank = false;
  let sawBeginPatch = false;
  let hasTaggedHeader = false;
  let sawMove = false;
  let sawRegisterPaste = false;

  const pushSection = (header: ParsedHeader): RawSection => {
    if (header.tagged) hasTaggedHeader = true;
    const next: RawSection = {
      path: header.path,
      tagged: header.tagged,
      hasBody: Boolean(header.hasImplicitBody),
      hasRegisterPaste: false,
    };
    sections.push(next);
    return next;
  };

  const normalizedPatch = patch.startsWith('\uFEFF') ? patch.slice(1) : patch;
  for (const rawLine of normalizedPatch.split(/\r?\n/)) {
    if (rawLine.startsWith('+')) {
      if (!sawFirstNonBlank) return empty;
      if (current) current.hasBody = true;
      continue;
    }
    const env = unwrapEnvelopeLine(rawLine);
    if (!env.marker && !env.rest) continue;
    if (env.marker === 'end') {
      if (!sawFirstNonBlank) return empty;
      break;
    }
    const wasFirst = !sawFirstNonBlank;
    sawFirstNonBlank = true;
    if (env.marker === 'begin') {
      sawBeginPatch = true;
      if (!env.rest) continue;
    }
    const line = env.rest;
    const header = parseSectionHeader(cwd, line);
    if (header) {
      current = pushSection(header);
      continue;
    }
    if (wasFirst) return empty;
    if (!current) continue;
    current.hasBody = true;
    if (/^MV(?=$|:|\s)/.test(line)) {
      sawMove = true;
    } else if (/^PUT\s/.test(line) && !line.endsWith(':')) {
      current.hasRegisterPaste = true;
      sawRegisterPaste = true;
    }
  }

  if (!sawBeginPatch && !hasTaggedHeader && !sawMove && !sawRegisterPaste) return empty;
  if (sawMove) return { recognized: true, filepaths: [], registerPastePaths: [] };

  const coalesced = new Map<string, { tagged: boolean; hasRegisterPaste: boolean }>();
  for (const section of sections) {
    if (!section.hasBody) continue;
    const prev = coalesced.get(section.path);
    coalesced.set(section.path, {
      tagged: Boolean(prev?.tagged) || section.tagged,
      hasRegisterPaste: Boolean(prev?.hasRegisterPaste) || section.hasRegisterPaste,
    });
  }

  const filepaths: string[] = [];
  const registerPastePaths: string[] = [];
  for (const [filepath, state] of coalesced.entries()) {
    if (state.hasRegisterPaste) {
      registerPastePaths.push(filepath);
    } else if (state.tagged) {
      filepaths.push(filepath);
    }
  }
  return { recognized: true, filepaths, registerPastePaths };
}

export function extractPatchFilepaths(cwd: string, input: unknown): string[] {
  return extractPatchResult(cwd, input).filepaths;
}

// --- Git Worktree Grouping & Path Filtering ---

type PathCaches = {
  root: Map<string, string | null>;
  canonical: Map<string, string | null>;
};

function createPathCaches(): PathCaches {
  return { root: new Map(), canonical: new Map() };
}

function getCanonicalPath(target: string, cache: Map<string, string | null>): string | undefined {
  const cached = cache.get(target);
  if (cached !== undefined) return cached ?? undefined;
  try {
    const resolved = realpathSync.native(target);
    cache.set(target, resolved);
    return resolved;
  } catch {
    cache.set(target, null);
    return undefined;
  }
}

function isGitMarker(gitPath: string): boolean {
  try {
    const st = statSync(gitPath);
    if (st.isDirectory()) return statSync(join(gitPath, 'HEAD')).isFile();
    return st.isFile() && st.size <= 4096;
  } catch {
    return false;
  }
}

function findGitWorktreeRoot(startDir: string, cache: Map<string, string | null>): string | undefined {
  let dir = resolve(startDir);
  while (true) {
    const cached = cache.get(dir);
    if (cached !== undefined) return cached ?? undefined;
    if (isGitMarker(join(dir, '.git'))) {
      cache.set(dir, dir);
      return dir;
    }
    const parent = dirname(dir);
    if (parent === dir) {
      cache.set(dir, null);
      return undefined;
    }
    dir = parent;
  }
}

function isWithinDir(root: string, filepath: string): boolean {
  const rel = relative(root, filepath);
  return rel.length > 0 && rel !== '..' && !rel.startsWith(`..${process.platform === 'win32' ? '\\' : '/'}`) && !isAbsolute(rel);
}

function isDotGitPath(repoRoot: string, filepath: string): boolean {
  return relative(repoRoot, filepath).split(/[\\/]/, 1)[0] === '.git';
}

function resolveMissingFile(
  filepath: string,
  canonicalCache: Map<string, string | null>,
): { physicalPath: string; existingDir: string } | undefined {
  const missingParts: string[] = [];
  let cursor = filepath;
  while (true) {
    try {
      if (lstatSync(cursor).isSymbolicLink()) return undefined;
    } catch {
      // Uncreated segment.
    }
    const parent = dirname(cursor);
    missingParts.push(basename(cursor));
    if (parent === cursor) return undefined;
    const ancestor = getCanonicalPath(parent, canonicalCache);
    if (ancestor) {
      try {
        if (!statSync(ancestor).isDirectory()) return undefined;
      } catch {
        return undefined;
      }
      return { physicalPath: join(ancestor, ...missingParts.reverse()), existingDir: ancestor };
    }
    cursor = parent;
  }
}

function resolveWorktreeFile(filepath: string, caches: PathCaches): WorktreeEntry | undefined {
  let physicalPath: string;
  let existingDir: string;
  try {
    physicalPath = realpathSync.native(filepath);
    if (!statSync(physicalPath).isFile()) return undefined;
    existingDir = dirname(physicalPath);
  } catch (error: any) {
    if (error?.code !== 'ENOENT') return undefined;
    const missing = resolveMissingFile(filepath, caches.canonical);
    if (!missing) return undefined;
    ({ physicalPath, existingDir } = missing);
  }

  const worktreeRoot = findGitWorktreeRoot(existingDir, caches.root);
  const canonicalRoot = worktreeRoot ? getCanonicalPath(worktreeRoot, caches.canonical) : undefined;
  if (!worktreeRoot || !canonicalRoot || !isWithinDir(canonicalRoot, physicalPath)) return undefined;
  if (isDotGitPath(canonicalRoot, physicalPath) || isDotGitPath(worktreeRoot, filepath)) return undefined;

  const realGitMarker = getCanonicalPath(join(worktreeRoot, '.git'), caches.canonical);
  if (realGitMarker) {
    try {
      if (statSync(realGitMarker).isDirectory() && isWithinDir(realGitMarker, physicalPath)) return undefined;
    } catch {
      // Ignore unreadable git marker.
    }
  }
  return { original: filepath, resolved: physicalPath, repoRoot: canonicalRoot };
}

function groupGitWorktreeEntries(filepaths: string[], excludedPaths?: string[]): WorktreeEntry[][] {
  const caches = createPathCaches();
  const excluded = new Set<string>();
  if (excludedPaths) {
    for (const rawExcluded of excludedPaths) {
      const resolved = resolveWorktreeFile(rawExcluded, caches);
      if (resolved) excluded.add(resolved.resolved);
    }
  }
  const byRepo = new Map<string, { entries: WorktreeEntry[]; seen: Set<string> }>();
  for (const rawPath of filepaths) {
    const resolved = resolveWorktreeFile(rawPath, caches);
    if (!resolved || excluded.has(resolved.resolved)) continue;
    let group = byRepo.get(resolved.repoRoot);
    if (!group) {
      group = { entries: [], seen: new Set() };
      byRepo.set(resolved.repoRoot, group);
    }
    if (!group.seen.has(resolved.resolved)) {
      group.seen.add(resolved.resolved);
      group.entries.push(resolved);
    }
  }
  return Array.from(byRepo.values(), (group) => group.entries);
}

function extractDirectFilepaths(cwd: string, input: unknown, fields: string[]): string[] {
  if (typeof input !== 'object' || input === null) return [];
  const rec = input as Record<string, unknown>;
  const results: string[] = [];
  for (const field of fields) {
    const val = rec[field];
    if (typeof val === 'string' && val.trim()) results.push(resolvePath(cwd, val.trim()));
    else if (Array.isArray(val)) {
      for (const entry of val) {
        if (typeof entry === 'string' && entry.trim()) results.push(resolvePath(cwd, entry.trim()));
      }
    }
  }
  return results;
}

function extractMutatingCalls(
  cwd: string,
  toolNameRaw: string,
  input: unknown,
  toolConfig: Awaited<ReturnType<typeof buildToolConfig>>,
): MutatingCall[] {
  const policy = toolConfig.toolPolicies.get(toolNameRaw);
  if (!policy || policy.kind === 'ignore') return [];
  const patch = toolNameRaw === 'edit' && policy.canonical === 'edit' && toolConfig.useBuiltinHashline
    ? extractPatchResult(cwd, input)
    : undefined;
  const candidatePaths = patch?.recognized ? patch.filepaths : extractDirectFilepaths(cwd, input, policy.filepath_fields);
  return groupGitWorktreeEntries(
    candidatePaths,
    patch?.recognized ? patch.registerPastePaths : undefined,
  ).map((entries) => ({
    toolNameRaw,
    toolName: policy.canonical,
    cwd: entries[0].repoRoot,
    entries,
    filepaths: entries.map((entry) => entry.resolved),
  }));
}

// --- Checkpoint Subprocess & Result Filtering ---

async function runCheckpoint(payload: CheckpointPayload): Promise<boolean> {
  return await new Promise<boolean>((resolvePromise) => {
    const child = spawn(GIT_AI_BIN, ['checkpoint', 'pi', '--hook-input', 'stdin'], { stdio: ['pipe', 'ignore', 'ignore'] });
    child.on('error', () => resolvePromise(false));
    child.stdin.on('error', () => resolvePromise(false));
    child.on('close', (code) => resolvePromise(code === 0));
    child.stdin.end(JSON.stringify(payload));
  });
}

function isNoopDetail(entry: Record<string, unknown>): boolean {
  return entry.diff === '' && entry.diffOmitted !== true && entry.op !== 'delete';
}

function pathExistsOnDisk(filepath: string): boolean {
  try {
    lstatSync(filepath);
    return true;
  } catch {
    return false;
  }
}

function inspectEditResult(
  call: MutatingCall,
  ctxCwd: string,
  details: unknown,
): { filepaths: string[]; dirtyFiles?: Record<string, string> } {
  if (typeof details !== 'object' || details === null) return { filepaths: call.filepaths };
  const record = details as Record<string, unknown>;
  if (record.move || record.sourcePath) return { filepaths: [] };

  const list = Array.isArray(record.results) ? record.results
    : Array.isArray(record.files) ? record.files
      : Array.isArray(record.perFileResults) ? record.perFileResults
        : typeof record.path === 'string' ? [record] : undefined;
  if (!list) {
    if (isNoopDetail(record)) return { filepaths: [] };
    if (record.op === 'delete' && call.filepaths.length === 1) {
      const target = call.filepaths[0];
      if (pathExistsOnDisk(target)) return { filepaths: [] };
      return { filepaths: [target], dirtyFiles: { [target]: '' } };
    }
    return { filepaths: call.filepaths };
  }
  if (list.length === 0) return { filepaths: [] };

  const caches = createPathCaches();
  const callByPath = new Map<string, WorktreeEntry>();
  for (const entry of call.entries) {
    callByPath.set(entry.resolved, entry);
    callByPath.set(entry.original, entry);
  }

  const edited: string[] = [];
  const seen = new Set<string>();
  const dirtyFiles: Record<string, string> = {};
  let hasDirty = false;

  for (const rawItem of list) {
    if (typeof rawItem !== 'object' || rawItem === null) continue;
    const item = rawItem as Record<string, unknown>;
    if (item.move || item.sourcePath) return { filepaths: [] };
    if (isNoopDetail(item) || typeof item.path !== 'string') continue;

    let matched: WorktreeEntry | undefined;
    for (const candidate of [resolvePath(ctxCwd, item.path), resolvePath(call.cwd, item.path)]) {
      const resolved = callByPath.get(candidate) ?? resolveWorktreeFile(candidate, caches);
      if (resolved && callByPath.has(resolved.resolved)) {
        matched = resolved;
        break;
      }
    }
    if (!matched) continue;

    if (item.op === 'delete') {
      if (pathExistsOnDisk(matched.resolved)) continue;
      dirtyFiles[matched.resolved] = '';
      hasDirty = true;
    }
    if (!seen.has(matched.resolved)) {
      seen.add(matched.resolved);
      edited.push(matched.resolved);
    }
  }
  return { filepaths: edited, ...(hasDirty ? { dirtyFiles } : {}) };
}

// --- Extension Lifecycle Hooks ---

export default function (pi: ExtensionAPI) {
  const pendingCalls = new Map<string, { model: string; calls: MutatingCall[] }>();
  const pendingBashCalls = new Map<string, PendingBashCall>();
  const toolConfigPromise = buildToolConfig();

  pi.on('tool_call', async (event, ctx) => {
    const sessionPath = ctx.sessionManager.getSessionFile();
    if (!sessionPath) return;
    const toolConfig = await toolConfigPromise;

    if (event.toolName === 'bash') {
      if (toolConfig.toolPolicies.get(event.toolName)?.kind === 'ignore') return;
      if (!findGitWorktreeRoot(ctx.cwd, new Map())) return;
      const sessionId = await resolveSessionId(sessionPath, ctx);
      if (!sessionId) return;
      const model = await resolveModel(sessionPath, ctx, event.toolCallId);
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
      if (ok) pendingBashCalls.set(event.toolCallId, { sessionId, sessionPath, cwd: ctx.cwd, model });
      else pendingBashCalls.delete(event.toolCallId);
      return;
    }

    const mutatingCalls = extractMutatingCalls(ctx.cwd, event.toolName, event.input, toolConfig);
    if (mutatingCalls.length === 0) return;
    const sessionId = await resolveSessionId(sessionPath, ctx);
    if (!sessionId) return;
    const model = await resolveModel(sessionPath, ctx, event.toolCallId);

    const acceptedCalls: MutatingCall[] = [];
    for (const call of mutatingCalls) {
      const ok = await runCheckpoint({
        hook_event_name: 'before_edit',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: call.cwd,
        model,
        tool_name: call.toolName,
        tool_name_raw: call.toolNameRaw,
        tool_use_id: event.toolCallId,
        will_edit_filepaths: call.filepaths,
      });
      if (ok) acceptedCalls.push(call);
    }
    if (acceptedCalls.length > 0) pendingCalls.set(event.toolCallId, { model, calls: acceptedCalls });
    else pendingCalls.delete(event.toolCallId);
  });

  pi.on('tool_result', async (event, ctx) => {
    const pendingBash = pendingBashCalls.get(event.toolCallId);
    if (pendingBash) {
      pendingBashCalls.delete(event.toolCallId);
      if (event.isError) return;
      const model = pendingBash.model
        || (await resolveModel(pendingBash.sessionPath, ctx, event.toolCallId));
      await runCheckpoint({
        hook_event_name: 'after_command',
        session_id: pendingBash.sessionId,
        session_path: pendingBash.sessionPath,
        cwd: pendingBash.cwd,
        model,
        tool_name: 'bash',
        tool_name_raw: 'bash',
        tool_use_id: event.toolCallId,
      });
      return;
    }

    const pending = pendingCalls.get(event.toolCallId);
    pendingCalls.delete(event.toolCallId);
    if (event.isError || !pending || pending.calls.length === 0) return;
    const sessionPath = ctx.sessionManager.getSessionFile();
    if (!sessionPath) return;
    const sessionId = await resolveSessionId(sessionPath, ctx);
    if (!sessionId) return;

    const model = pending.model || (await resolveModel(sessionPath, ctx, event.toolCallId));
    const details = (event as { details?: unknown }).details;
    for (const call of pending.calls) {
      const filtered = call.toolName === 'edit' ? inspectEditResult(call, ctx.cwd, details) : { filepaths: call.filepaths };
      if (filtered.filepaths.length === 0) continue;
      await runCheckpoint({
        hook_event_name: 'after_edit',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: call.cwd,
        model,
        tool_name: call.toolName,
        tool_name_raw: call.toolNameRaw,
        tool_use_id: event.toolCallId,
        edited_filepaths: filtered.filepaths,
        ...(filtered.dirtyFiles ? { dirty_files: filtered.dirtyFiles } : {}),
      });
    }
  });
}
