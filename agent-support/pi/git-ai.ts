import type { ExtensionAPI } from "@mariozechner/pi-coding-agent";
import { spawn } from "node:child_process";
import { lstatSync, readlinkSync, realpathSync, statSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, dirname, isAbsolute, join, parse, relative, resolve, sep } from "node:path";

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

// --- Override Configuration ---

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
  const useBuiltinHashline = !Object.prototype.hasOwnProperty.call(override?.tools ?? {}, 'edit');
  const mergedPolicies = new Map<string, ToolOverridePolicy>(
    Object.entries({
      ...DEFAULT_TOOL_POLICIES,
      ...(override?.tools ?? {}),
    }),
  );

  return {
    toolPolicies: mergedPolicies,
    useBuiltinHashline,
  };
}

type MutatingCall = {
  toolNameRaw: string;
  toolName: CanonicalToolName;
  isBuiltinEdit: boolean;
  entries: Array<{ original: string; resolved: string; repoRoot: string }>;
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
  dirty_files?: Record<string, string>;
};

// --- Session & Model Resolution ---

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

function assistantMessageModelForToolCall(entry: any, toolCallId: string): string | undefined {
  if (entry?.type !== 'message' || entry?.message?.role !== 'assistant') return undefined;
  const model = typeof entry.message.model === 'string' ? entry.message.model.trim() : '';
  if (!model || !Array.isArray(entry.message.content)) return undefined;
  for (const block of entry.message.content) {
    if (
      block
      && typeof block === 'object'
      && (block.type === 'toolCall' || block.type === 'tool_use')
      && block.id === toolCallId
    ) {
      return model;
    }
  }
  return undefined;
}

async function readSessionModels(
  sessionPath: string,
  toolCallId?: string,
): Promise<{ toolCallModel?: string; latestModel: string }> {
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
    if (entry?.type !== 'message' || entry?.message?.role !== 'assistant') continue;
    const model = typeof entry.message.model === 'string' ? entry.message.model.trim() : '';
    if (!model) continue;
    if (!latestModel) latestModel = model;
    if (toolCallId && !toolCallModel) {
      toolCallModel = assistantMessageModelForToolCall(entry, toolCallId);
    }
    if (latestModel && (!toolCallId || toolCallModel)) break;
  }

  return { toolCallModel, latestModel };
}

async function resolveSessionId(sessionPath: string, ctx: any): Promise<string | undefined> {
  const live = ctx?.sessionManager?.getSessionId?.();
  if (typeof live === 'string' && live.trim().length > 0) {
    return live;
  }
  return await readSessionId(sessionPath).catch(() => undefined);
}

async function resolveModel(
  sessionPath: string,
  ctx: any,
  toolCallId?: string,
): Promise<string> {
  let hasLiveEntries = false;
  if (toolCallId) {
    try {
      const liveEntries = ctx?.sessionManager?.getBranch?.() ?? ctx?.sessionManager?.getEntries?.();
      if (Array.isArray(liveEntries)) {
        hasLiveEntries = true;
        for (let i = liveEntries.length - 1; i >= 0; i -= 1) {
          const match = assistantMessageModelForToolCall(liveEntries[i], toolCallId);
          if (match) return match;
        }
      }
    } catch {
      // Fall back to session JSONL / ctx.model.
    }
  }

  const live = ctx?.model?.id;
  const liveModel = typeof live === 'string' && live.trim().length > 0 ? live.trim() : '';

  // When the host exposes the active in-memory session branch and ctx.model is set,
  // avoid re-reading and parsing the full session JSONL on the hot path.
  if (hasLiveEntries && liveModel) {
    return liveModel;
  }

  const sessionModels = await readSessionModels(
    sessionPath,
    hasLiveEntries ? undefined : toolCallId,
  ).catch(() => ({
    toolCallModel: undefined,
    latestModel: '',
  }));
  if (sessionModels.toolCallModel) {
    return sessionModels.toolCallModel;
  }
  if (liveModel) {
    return liveModel;
  }
  return sessionModels.latestModel;
}

// --- OMP/Pi Hashline Patch Parser ---

const HASHLINE_MARKERS = ['*** Begin Patch', '*** End Patch', '*** Abort'] as const;
const APPLY_PATCH_LABEL_RE =
  /^(?:update|add|delete|move)(?:[^a-zA-Z0-9]*?(?:file|to))?[^a-zA-Z0-9]*:\s*/i;
const URI_SCHEME_RE = /^@?[a-zA-Z][a-zA-Z0-9+.-]+:\//;
const COLON_PATH_PREFIX_RE = /^:(?:[/\\~]|\.\.?\/|[a-zA-Z]:)/;
const AT_PATH_PREFIX_RE = /^@(?:[/\\]|~(?:$|\/)|[a-zA-Z]:)/;
const UNICODE_SPACE_RE = /[\u00A0\u2000-\u200A\u202F\u205F\u3000]/g;
const CHECKPOINT_FAILURE_STDERR_LINE_RE =
  /^(?:pi preset error:|Error: file path must be absolute:|Skipping checkpoint because repository is excluded|Background worker unavailable:|Failed to send checkpoint to background worker:)/;
const MAX_CHECKPOINT_CANDIDATES = 4000;
const MAX_CHECKPOINT_FILES = 1000;
const MAX_CHECKPOINT_WORKTREES = 8;
const MAX_STDERR_LINE_BYTES = 512;

function isUnicodeWhitespace(ch: string): boolean {
  return /\p{White_Space}/u.test(ch);
}

function trimStartWhitespace(text: string): string {
  let start = 0;
  while (start < text.length && isUnicodeWhitespace(text[start])) start += 1;
  return start === 0 ? text : text.slice(start);
}

function trimEndWhitespace(text: string): string {
  let end = text.length;
  while (end > 0 && isUnicodeWhitespace(text[end - 1])) end -= 1;
  return end === text.length ? text : text.slice(0, end);
}

function trimWhitespace(text: string): string {
  return trimEndWhitespace(trimStartWhitespace(text));
}

function resolveFileUrl(cwd: string, urlText: string): string | undefined {
  const rest = urlText.slice('file://'.length);
  if (!rest.startsWith('/') || rest.startsWith('//')) {
    // Reject authority forms (including `file://localhost/...`, where OMP treats
    // `localhost/...` as a relative path rather than `/...`) and UNC hosts.
    return undefined;
  }

  let decoded: string;
  try {
    decoded = decodeURIComponent(rest);
  } catch {
    return undefined;
  }
  if (/^[/\\]{2}/.test(decoded)) {
    return undefined;
  }
  if (process.platform === 'win32' && /^\/[a-zA-Z]:/.test(decoded)) {
    decoded = decoded.slice(1);
  }
  return resolve(cwd, decoded);
}

// Mirror OMP `unwrap_hashline_header_path`: strip a strict `[path]` / `[path#XXXX]`
// wrapper without trimming interior whitespace.
function unwrapHashlineHeaderPath(target: string): string {
  const trimmed = trimEndWhitespace(target);
  if (trimmed.length < 2 || !trimmed.startsWith('[') || !trimmed.endsWith(']')) {
    return target;
  }
  const inner = trimmed.slice(1, -1);
  const separator = inner.lastIndexOf('#');
  if (separator >= 0) {
    const tag = inner.slice(separator + 1);
    if (!/^[0-9a-fA-F]{4}$/.test(tag)) return target;
    const path = inner.slice(0, separator);
    return path.length > 0 ? path : target;
  }
  return inner.length > 0 ? inner : target;
}

// Direct filesystem path fields (`edit`/`write` `{ path }`) keep baseline semantics:
// POSIX colons/backslashes (`report:2026.txt`, `~\x`, `:./x`) stay literal.
function resolveDirectPath(cwd: string, pathValue: string): string {
  return isAbsolute(pathValue) ? pathValue : resolve(cwd, pathValue);
}

function normalizeDirectFilepaths(cwd: string, rawPaths: unknown[]): string[] {
  const unique = new Set<string>();
  for (const rawPath of rawPaths) {
    if (typeof rawPath !== 'string' || trimWhitespace(rawPath).length === 0) continue;
    unique.add(resolveDirectPath(cwd, rawPath));
  }
  return [...unique];
}

// Resolve hashline patch header paths aligned with OMP `PathPolicy::resolve` / `expand_path`.
function resolvePatchPath(cwd: string, pathValue: string): string | undefined {
  const display = unwrapHashlineHeaderPath(pathValue);
  if (URI_SCHEME_RE.test(display)) {
    const schemeTarget = display.startsWith('@') ? display.slice(1) : display;
    if (!/^file:\/\//i.test(schemeTarget)) {
      return undefined;
    }
    const folded = display.replace(UNICODE_SPACE_RE, ' ');
    return display.startsWith('@') ? resolve(cwd, folded) : resolveFileUrl(cwd, folded);
  }

  let normalized = COLON_PATH_PREFIX_RE.test(display) ? display.slice(1) : display;
  if (AT_PATH_PREFIX_RE.test(normalized)) {
    normalized = normalized.slice(1);
  }
  normalized = normalized.replace(UNICODE_SPACE_RE, ' ');
  if (normalized === '~') return homedir();
  if (normalized.startsWith('~/') || normalized.startsWith('~\\')) {
    return resolve(homedir(), normalized.slice(2));
  }
  if (normalized.startsWith('~')) {
    return resolve(homedir(), normalized.slice(1));
  }
  return resolve(cwd, normalized);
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

function unquotePath(raw: string): string {
  if (
    raw.length >= 2
    && ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'")))
  ) {
    return raw.slice(1, -1);
  }
  return raw;
}

function stripPathStars(path: string): string {
  let stars = 0;
  while (stars < 3 && stars < path.length && path.charCodeAt(stars) === 0x2A) stars += 1;
  return trimStartWhitespace(path.slice(stars));
}

function stripApplyPatchPathNoise(path: string): string {
  const withoutStars = stripPathStars(path);
  return stripPathStars(withoutStars.replace(APPLY_PATCH_LABEL_RE, ''));
}

function normalizeHeaderPath(raw: string): string {
  return stripApplyPatchPathNoise(unquotePath(trimWhitespace(raw)));
}

function hasOrphanBracket(pathText: string): boolean {
  let depth = 0;
  for (const ch of pathText) {
    if (ch === '[') {
      depth += 1;
    } else if (ch === ']') {
      if (depth === 0) return true;
      depth -= 1;
    }
  }
  return false;
}

function isPlaceholderTag(tag: string): boolean {
  let count = 0;
  for (const ch of tag) {
    count += 1;
    if (count > 16 || isUnicodeWhitespace(ch) || '#./\\:[]'.includes(ch)) {
      return false;
    }
  }
  return true;
}

type ParsedHeader = {
  path: string | undefined;
  tagged: boolean;
};

function parseSectionHeader(cwd: string, line: string): ParsedHeader | undefined {
  if (!line.startsWith('[') || !line.endsWith(']')) return undefined;
  const body = line.slice(1, -1);
  if (!body) return undefined;

  // Strict `parse_header` path before falling back to OMP's `recover_header`.
  const separator = body.lastIndexOf('#');
  if (separator < 0) {
    if (hasOrphanBracket(body)) return undefined;
    const cleaned = normalizeHeaderPath(body);
    return cleaned ? { path: resolvePatchPath(cwd, cleaned), tagged: false } : undefined;
  }
  const strictTag = body.slice(separator + 1);
  const strictPath = body.slice(0, separator);
  if (separator > 0 && !hasOrphanBracket(strictPath) && /^[0-9a-fA-F]{4}$/.test(strictTag)) {
    const cleaned = normalizeHeaderPath(strictPath);
    return cleaned ? { path: resolvePatchPath(cwd, cleaned), tagged: true } : undefined;
  }

  // `recover_header`: strip leading stars/operation label before re-splitting `#TAG`.
  const recoveredBody = stripApplyPatchPathNoise(trimWhitespace(body));
  if (!recoveredBody) return undefined;
  const recSep = recoveredBody.lastIndexOf('#');
  if (recSep > 0) {
    const recTag = recoveredBody.slice(recSep + 1);
    const recPath = recoveredBody.slice(0, recSep);
    if (/^[0-9a-fA-F]{4}$/.test(recTag)) {
      if (hasOrphanBracket(recPath)) return undefined;
      const cleaned = normalizeHeaderPath(recPath);
      return cleaned ? { path: resolvePatchPath(cwd, cleaned), tagged: true } : undefined;
    }
    // Mirror OMP `is_placeholder_tag`: e.g. `[draft.ts#AUTO]` starts an untagged section
    // so empty placeholder sections do not break parsing or leak into the prior section.
    if (isPlaceholderTag(recTag)) {
      if (recPath.includes('#') || hasOrphanBracket(recPath)) return undefined;
      const cleaned = normalizeHeaderPath(recPath);
      return cleaned ? { path: resolvePatchPath(cwd, cleaned), tagged: false } : undefined;
    }
  }
  if (recoveredBody.includes('#') || hasOrphanBracket(recoveredBody)) return undefined;
  const cleaned = normalizeHeaderPath(recoveredBody);
  return cleaned ? { path: resolvePatchPath(cwd, cleaned), tagged: false } : undefined;
}

type PatchExtraction = {
  recognized: boolean;
  filepaths: string[];
};

// OMP body-backed AI `PUT` operations always end with `:` (`PUT 1.=2:`, `PUT >$:`);
// colonless `PUT` operations (`PUT >$ @saved`, `PUT 1.=2 @saved`, anonymous `PUT >$`)
// paste existing lines captured by `CUT`.
function isRegisterPasteOp(trimmedOp: string): boolean {
  return (
    trimmedOp.startsWith('PUT')
    && trimmedOp.length > 3
    && isUnicodeWhitespace(trimmedOp[3])
    && !trimmedOp.endsWith(':')
  );
}

function extractPatchResult(cwd: string, input: unknown): PatchExtraction {
  const empty: PatchExtraction = { recognized: false, filepaths: [] };
  // Mirror OMP `stream_json.rs`: a present `input` wins even when non-string,
  // otherwise fall back to `_input`.
  const patch = typeof input === 'string'
    ? input
    : input !== null && typeof input === 'object'
      ? (input as { input?: unknown }).input !== undefined
        ? (input as { input?: unknown }).input
        : (input as { _input?: unknown })._input
      : undefined;
  if (typeof patch !== 'string') return empty;

  type RawSection = {
    path: string | undefined;
    tagged: boolean;
    hasBody: boolean;
    hasRegisterPaste: boolean;
  };

  const rawSections: RawSection[] = [];
  let current: RawSection | undefined;
  let sawFirstNonBlank = false;
  let sawBeginPatch = false;
  let hasTaggedHeader = false;
  let sawMove = false;

  for (let start = patch.charCodeAt(0) === 0xFEFF ? 1 : 0; start < patch.length;) {
    const end = patch.indexOf('\n', start);
    const lineEnd = end < 0 ? patch.length : end;
    if (start < lineEnd && patch.charCodeAt(start) === 0x2B) {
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
        hasRegisterPaste: false,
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
        hasRegisterPaste: false,
      };
      rawSections.push(current);
      continue;
    }

    if (!current) continue;
    current.hasBody = true;

    // Whole-file `MV` copies existing human lines to a destination path; withhold
    // the patch fail-closed so moved human code is never attributed to Pi.
    // Register-backed `PUT` pastes existing lines from `CUT`; conservatively skip
    // those target files so pasted human code is not attributed to Pi.
    const trimmedOp = trimStartWhitespace(originalLine);
    if (
      trimmedOp.startsWith('MV')
      && (trimmedOp.length === 2 || trimmedOp[2] === ':' || isUnicodeWhitespace(trimmedOp[2]))
    ) {
      sawMove = true;
    } else if (isRegisterPasteOp(trimmedOp)) {
      current.hasRegisterPaste = true;
    }
  }

  const recognized = sawBeginPatch || hasTaggedHeader || sawMove;
  if (!recognized) return empty;
  if (sawMove) return { recognized: true, filepaths: [] };

  const coalesced = new Map<string, { tagged: boolean; hasRegisterPaste: boolean }>();
  for (const section of rawSections) {
    if (!section.hasBody || !section.path) continue;
    const prev = coalesced.get(section.path);
    coalesced.set(section.path, {
      tagged: Boolean(prev?.tagged) || section.tagged,
      hasRegisterPaste: Boolean(prev?.hasRegisterPaste) || section.hasRegisterPaste,
    });
  }

  const filepaths: string[] = [];
  for (const [filepath, state] of coalesced.entries()) {
    if (state.tagged && !state.hasRegisterPaste) filepaths.push(filepath);
  }
  return { recognized: true, filepaths };
}

// Extract edited file paths from OMP/Pi hashline patch payloads.
// Whole-file `MV` patches are withheld fail-closed; targets with register-backed `PUT` pastes are skipped.
export function extractPatchFilepaths(cwd: string, input: unknown): string[] {
  return extractPatchResult(cwd, input).filepaths;
}

// --- Git Worktree & Symlink Isolation ---

function getCanonicalPath(target: string, cache: Map<string, string | null>): string | undefined {
  const cached = cache.get(target);
  if (cached !== undefined) return cached ?? undefined;
  try {
    const real = realpathSync.native(target);
    cache.set(target, real);
    return real;
  } catch {
    cache.set(target, null);
    return undefined;
  }
}

function findGitWorktreeRoot(startDir: string, cache: Map<string, string | null>): string | undefined {
  const visited: string[] = [];
  let cursor = startDir;
  while (true) {
    const cached = cache.get(cursor);
    if (cached !== undefined) {
      for (const dir of visited) cache.set(dir, cached);
      return cached ?? undefined;
    }
    visited.push(cursor);
    const gitMarker = join(cursor, '.git');
    let isGitRoot = false;
    try {
      const st = statSync(gitMarker);
      if (st.isFile()) {
        isGitRoot = true;
      } else if (st.isDirectory()) {
        try {
          isGitRoot = statSync(join(gitMarker, 'HEAD')).isFile();
        } catch (headErr: any) {
          if (headErr?.code !== 'ENOENT' && headErr?.code !== 'ENOTDIR') {
            return undefined;
          }
          isGitRoot = false;
        }
      }
    } catch (gitErr: any) {
      if (gitErr?.code !== 'ENOENT' && gitErr?.code !== 'ENOTDIR') {
        return undefined;
      }
      isGitRoot = false;
    }
    if (isGitRoot) {
      for (const dir of visited) cache.set(dir, cursor);
      return cursor;
    }
    const parent = dirname(cursor);
    if (parent === cursor) {
      for (const dir of visited) cache.set(dir, null);
      return undefined;
    }
    cursor = parent;
  }
}

function hasDotGitSegment(relPath: string): boolean {
  return relPath.split(sep).some((segment) =>
    (process.platform === 'darwin' || process.platform === 'win32')
      ? segment.toLowerCase() === '.git'
      : segment === '.git',
  );
}

function isInsideCanonicalWorktree(physicalPath: string, canonicalRoot: string): boolean {
  const rel = relative(canonicalRoot, physicalPath);
  if (!rel || rel === '..' || rel.startsWith(`..${sep}`) || isAbsolute(rel)) {
    return false;
  }
  return !hasDotGitSegment(rel);
}

const PATH_COMPONENT_SEP_RE = process.platform === 'win32' ? /[/\\]+/ : /\/+/;

function hasCrossWorktreeSymlink(
  filepath: string,
  rootCache: Map<string, string | null>,
  canonicalCache: Map<string, string | null>,
): boolean {
  const initialRoot = parse(filepath).root;
  const remaining = filepath.slice(initialRoot.length).split(PATH_COMPONENT_SEP_RE).filter(Boolean).reverse();
  let current = initialRoot;
  let hops = 0;

  while (remaining.length > 0) {
    const part = remaining.pop()!;
    if (part === '.') continue;
    if (part === '..') {
      current = dirname(current);
      continue;
    }
    const next = join(current, part);
    let isLink = false;
    try {
      isLink = lstatSync(next).isSymbolicLink();
    } catch (err: any) {
      return err?.code !== 'ENOENT' && err?.code !== 'ENOTDIR';
    }
    if (!isLink) {
      current = next;
      continue;
    }
    hops += 1;
    if (hops > 32) return true;

    const parentRoot = findGitWorktreeRoot(current, rootCache);
    if (parentRoot) {
      const realTarget = getCanonicalPath(next, canonicalCache);
      if (!realTarget) return true;
      let targetDir: string;
      try {
        targetDir = statSync(realTarget).isDirectory() ? realTarget : dirname(realTarget);
      } catch {
        return true;
      }
      const targetRoot = findGitWorktreeRoot(targetDir, rootCache);
      if (
        !targetRoot
        || getCanonicalPath(parentRoot, canonicalCache) !== getCanonicalPath(targetRoot, canonicalCache)
      ) {
        return true;
      }
    }

    let rawTarget: string;
    try {
      rawTarget = readlinkSync(next);
    } catch {
      return true;
    }
    const targetRoot = parse(rawTarget).root;
    const targetParts = rawTarget.slice(targetRoot.length).split(PATH_COMPONENT_SEP_RE).filter(Boolean);
    if (targetRoot) {
      current = targetRoot === '\\' && /^[a-zA-Z]:/.test(current) ? parse(current).root : targetRoot;
    }
    for (let i = targetParts.length - 1; i >= 0; i -= 1) {
      remaining.push(targetParts[i]);
    }
  }
  return false;
}

type ResolvedWorktreeFile = {
  repoRoot: string;
  resolved: string;
};

function resolveWorktreeFile(
  filepath: string,
  preserveSymlinkLeaf: boolean,
  requireExistingFile: boolean,
  rootCache: Map<string, string | null>,
  canonicalCache: Map<string, string | null>,
): ResolvedWorktreeFile | undefined {
  let physicalPath: string;
  let existingDir: string;
  try {
    physicalPath = realpathSync.native(filepath);
    if (!statSync(physicalPath).isFile()) return undefined;
    existingDir = dirname(physicalPath);
  } catch (error: any) {
    if (requireExistingFile || error?.code !== 'ENOENT') {
      return undefined;
    }
    const missingParts: string[] = [];
    let cursor = filepath;
    let canonicalAncestor: string | undefined;
    while (true) {
      // Reject dangling leaf or parent symlinks.
      try {
        if (lstatSync(cursor).isSymbolicLink()) return undefined;
      } catch {
        // Missing component without a symlink is valid for `write` / post-`REM`.
      }
      const parent = dirname(cursor);
      missingParts.push(basename(cursor));
      if (parent === cursor) return undefined;
      canonicalAncestor = getCanonicalPath(parent, canonicalCache);
      if (canonicalAncestor) {
        try {
          if (!statSync(canonicalAncestor).isDirectory()) return undefined;
        } catch {
          return undefined;
        }
        break;
      }
      cursor = parent;
    }
    physicalPath = join(canonicalAncestor, ...missingParts.reverse());
    if (pathExistsOnDisk(physicalPath)) return undefined;
    existingDir = canonicalAncestor;
  }

  const physicalRoot = findGitWorktreeRoot(existingDir, rootCache);
  if (!physicalRoot) return undefined;
  const canonicalRoot = getCanonicalPath(physicalRoot, canonicalCache);
  if (!canonicalRoot || !isInsideCanonicalWorktree(physicalPath, canonicalRoot)) {
    return undefined;
  }
  const lexicalRel = relative(physicalRoot, filepath);
  if (lexicalRel && lexicalRel !== '..' && !lexicalRel.startsWith(`..${sep}`) && !isAbsolute(lexicalRel) && hasDotGitSegment(lexicalRel)) {
    return undefined;
  }
  const lexicalRoot = findGitWorktreeRoot(dirname(filepath), rootCache);
  if (lexicalRoot && lexicalRoot !== physicalRoot) {
    const symlinkedRel = relative(lexicalRoot, filepath);
    if (symlinkedRel && symlinkedRel !== '..' && !symlinkedRel.startsWith(`..${sep}`) && !isAbsolute(symlinkedRel) && hasDotGitSegment(symlinkedRel)) {
      return undefined;
    }
  }
  if (hasCrossWorktreeSymlink(filepath, rootCache, canonicalCache)) {
    return undefined;
  }

  let resolvedPath = physicalPath;
  if (preserveSymlinkLeaf) {
    let isLeafLink = false;
    try {
      isLeafLink = lstatSync(filepath).isSymbolicLink();
    } catch {
      isLeafLink = false;
    }
    if (isLeafLink) {
      const realParent = getCanonicalPath(dirname(filepath), canonicalCache);
      if (!realParent) return undefined;
      const parentRoot = findGitWorktreeRoot(realParent, rootCache);
      if (!parentRoot || getCanonicalPath(parentRoot, canonicalCache) !== canonicalRoot) {
        return undefined;
      }
      const linkEntry = join(realParent, basename(filepath));
      if (!isInsideCanonicalWorktree(linkEntry, canonicalRoot)) return undefined;
      resolvedPath = linkEntry;
    }
  }

  return { repoRoot: canonicalRoot, resolved: resolvedPath };
}

function groupGitWorktreeEntries(
  filepaths: string[],
  preserveSymlinkLeaf: boolean,
  requireExistingFile: boolean,
): Array<Array<{ original: string; resolved: string; repoRoot: string }>> {
  const rootCache = new Map<string, string | null>();
  const canonicalCache = new Map<string, string | null>();
  const byRepo = new Map<
    string,
    { entries: Array<{ original: string; resolved: string; repoRoot: string }>; seen: Set<string> }
  >();

  const candidateLimit = Math.min(filepaths.length, MAX_CHECKPOINT_CANDIDATES);
  for (let i = 0; i < candidateLimit; i += 1) {
    const filepath = filepaths[i];
    const match = resolveWorktreeFile(
      filepath,
      preserveSymlinkLeaf,
      requireExistingFile,
      rootCache,
      canonicalCache,
    );
    if (!match) continue;
    let bucket = byRepo.get(match.repoRoot);
    if (!bucket) {
      if (byRepo.size >= MAX_CHECKPOINT_WORKTREES) continue;
      bucket = { entries: [], seen: new Set() };
      byRepo.set(match.repoRoot, bucket);
    }
    if (bucket.entries.length >= MAX_CHECKPOINT_FILES || bucket.seen.has(match.resolved)) {
      continue;
    }
    bucket.seen.add(match.resolved);
    bucket.entries.push({ original: filepath, resolved: match.resolved, repoRoot: match.repoRoot });
  }

  return [...byRepo.values()].map((bucket) => bucket.entries);
}

function extractDirectFilepaths(input: any, filepathFields: string[]): string[] {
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

function extractMutatingCalls(
  cwd: string,
  toolNameRaw: string,
  input: unknown,
  toolConfig: {
    toolPolicies: Map<string, ToolOverridePolicy>;
    useBuiltinHashline: boolean;
  },
): MutatingCall[] {
  const policy = toolConfig.toolPolicies.get(toolNameRaw);
  if (!policy || policy.kind !== 'mutating') {
    return [];
  }

  const isBuiltinEdit = toolNameRaw === 'edit' && toolConfig.useBuiltinHashline;
  let rawFilepaths: string[] | undefined;
  let isHashlinePatch = false;
  if (isBuiltinEdit) {
    const patch = extractPatchResult(cwd, input);
    if (patch.recognized) {
      isHashlinePatch = true;
      rawFilepaths = patch.filepaths;
    }
  }
  rawFilepaths ??= normalizeDirectFilepaths(
    cwd,
    extractDirectFilepaths(input as any, policy.filepath_fields),
  );

  if (rawFilepaths.length === 0) return [];

  return groupGitWorktreeEntries(
    rawFilepaths,
    policy.canonical === 'rename',
    isHashlinePatch,
  ).map((entries) => ({
    toolNameRaw,
    toolName: policy.canonical,
    isBuiltinEdit,
    entries,
    filepaths: entries.map((entry) => entry.resolved),
  }));
}

// --- Checkpoint Subprocess & Result Filtering ---

async function runCheckpoint(payload: CheckpointPayload): Promise<boolean> {
  return await new Promise<boolean>((resolvePromise) => {
    const child = spawn(GIT_AI_BIN, ['checkpoint', 'pi', '--hook-input', 'stdin'], {
      stdio: ['pipe', 'ignore', 'pipe'],
    });

    let failedOnStderr = false;
    let pendingLine = '';
    const checkLine = (line: string) => {
      if (!failedOnStderr && CHECKPOINT_FAILURE_STDERR_LINE_RE.test(line)) {
        failedOnStderr = true;
      }
    };
    child.stderr?.setEncoding('utf8');
    child.stderr?.on('data', (chunk: string) => {
      if (failedOnStderr) return;
      let start = 0;
      for (let i = 0; i < chunk.length; i += 1) {
        if (chunk.charCodeAt(i) === 0x0A) {
          const tail = i > start && chunk.charCodeAt(i - 1) === 0x0D ? i - 1 : i;
          checkLine(pendingLine + chunk.slice(start, tail));
          pendingLine = '';
          start = i + 1;
          if (failedOnStderr) return;
        }
      }
      if (start < chunk.length && pendingLine.length < MAX_STDERR_LINE_BYTES) {
        pendingLine += chunk.slice(start, start + (MAX_STDERR_LINE_BYTES - pendingLine.length));
      }
    });

    child.on('error', () => resolvePromise(false));
    child.stdin.on('error', () => resolvePromise(false));
    child.on('close', (code) => {
      if (pendingLine) checkLine(pendingLine.replace(/\r$/, ''));
      resolvePromise(code === 0 && !failedOnStderr);
    });
    child.stdin.end(JSON.stringify(payload));
  });
}

function isNoopEntry(entry: Record<string, unknown>): boolean {
  if (
    entry.diff !== ''
    || entry.diffOmitted
    || typeof entry.path !== 'string'
    || entry.move
    || entry.sourcePath
  ) {
    return false;
  }
  if (entry.op === undefined || entry.op === 'noop') {
    return true;
  }
  // OMP native FileOp::Noop serializes as op: "update", diff: "", and oldText === newText
  // (or both undefined when snapshotsPruned: true), even when firstChangedLine is populated.
  return entry.op === 'update' && entry.oldText === entry.newText;
}

type EditResultFilter = {
  skipAll: boolean;
  confirmedPaths?: Set<string>;
  deletedPaths?: Set<string>;
};

function resolveConfirmedPaths(
  rawPaths: string[],
  rootCache: Map<string, string | null>,
  canonicalCache: Map<string, string | null>,
): Set<string> {
  const confirmed = new Set<string>();
  const limit = Math.min(rawPaths.length, MAX_CHECKPOINT_CANDIDATES);
  for (let i = 0; i < limit; i += 1) {
    const resolved = resolveWorktreeFile(rawPaths[i], false, false, rootCache, canonicalCache)?.resolved;
    if (resolved) confirmed.add(resolved);
  }
  return confirmed;
}

function pathExistsOnDisk(filepath: string): boolean {
  try {
    lstatSync(filepath);
    return true;
  } catch (err) {
    const code = (err as NodeJS.ErrnoException)?.code;
    return code !== 'ENOENT' && code !== 'ENOTDIR';
  }
}

function resolveDetailEntry(
  cwd: string,
  entry: Record<string, unknown>,
  rootCache: Map<string, string | null>,
  canonicalCache: Map<string, string | null>,
): string | undefined {
  if (typeof entry.path !== 'string') return undefined;
  const resolved = resolveWorktreeFile(
    resolveDirectPath(cwd, entry.path),
    false,
    false,
    rootCache,
    canonicalCache,
  )?.resolved;
  if (!resolved) return undefined;
  // If OMP confirmed deletion of this file yet a path exists on disk again at
  // tool_result, another writer recreated it; skip after_edit so human content
  // is not attributed to Pi.
  if (entry.op === 'delete' && pathExistsOnDisk(resolved)) return undefined;
  return resolved;
}

function inspectEditResult(
  cwd: string,
  finalInput: unknown,
  details: unknown,
  rootCache: Map<string, string | null>,
  canonicalCache: Map<string, string | null>,
): EditResultFilter {
  let inputConfirmed: Set<string> | undefined;
  if (finalInput !== undefined) {
    const finalPatch = extractPatchResult(cwd, finalInput);
    if (finalPatch.recognized) {
      if (finalPatch.filepaths.length === 0) return { skipAll: true };
      inputConfirmed = resolveConfirmedPaths(finalPatch.filepaths, rootCache, canonicalCache);
    } else {
      const direct = normalizeDirectFilepaths(cwd, extractDirectFilepaths(finalInput as any, ['path']));
      if (direct.length === 0) return { skipAll: true };
      inputConfirmed = resolveConfirmedPaths(direct, rootCache, canonicalCache);
    }
    if (inputConfirmed.size === 0) return { skipAll: true };
  }

  let detailsConfirmed: Set<string> | undefined;
  const deletedPaths = new Set<string>();
  if (typeof details === 'object' && details !== null) {
    const record = details as Record<string, unknown>;
    if (record.move || record.sourcePath) return { skipAll: true };

    if (Array.isArray(record.perFileResults)) {
      if (record.perFileResults.length === 0) return { skipAll: true };
      detailsConfirmed = new Set<string>();
      let inspected = 0;
      for (const rawEntry of record.perFileResults) {
        if (typeof rawEntry !== 'object' || rawEntry === null) continue;
        const entry = rawEntry as Record<string, unknown>;
        if (entry.move || entry.sourcePath) return { skipAll: true };
        if (isNoopEntry(entry)) continue;
        if (inspected >= MAX_CHECKPOINT_CANDIDATES) continue;
        inspected += 1;
        const resolved = resolveDetailEntry(cwd, entry, rootCache, canonicalCache);
        if (resolved) {
          detailsConfirmed.add(resolved);
          if (entry.op === 'delete') deletedPaths.add(resolved);
        }
      }
      if (detailsConfirmed.size === 0) return { skipAll: true };
    } else if (typeof record.path === 'string') {
      if (isNoopEntry(record)) return { skipAll: true };
      detailsConfirmed = new Set<string>();
      const resolved = resolveDetailEntry(cwd, record, rootCache, canonicalCache);
      if (resolved) {
        detailsConfirmed.add(resolved);
        if (record.op === 'delete') deletedPaths.add(resolved);
      }
      if (detailsConfirmed.size === 0) return { skipAll: true };
    }
  }

  const deleted = deletedPaths.size > 0 ? deletedPaths : undefined;
  if (detailsConfirmed && inputConfirmed) {
    const intersection = new Set<string>();
    for (const p of detailsConfirmed) {
      if (inputConfirmed.has(p)) intersection.add(p);
    }
    return intersection.size === 0
      ? { skipAll: true }
      : { skipAll: false, confirmedPaths: intersection, deletedPaths: deleted };
  }

  const confirmedPaths = detailsConfirmed ?? inputConfirmed;
  return confirmedPaths
    ? { skipAll: false, confirmedPaths, deletedPaths: deleted }
    : { skipAll: false, deletedPaths: deleted };
}

// --- Extension Lifecycle Hooks ---

export default function (pi: ExtensionAPI) {
  const pendingCalls = new Map<string, { model: string; calls: MutatingCall[] }>();
  const pendingBashCalls = new Map<string, string>();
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
      if (ok) {
        pendingBashCalls.set(event.toolCallId, model);
      } else {
        pendingBashCalls.delete(event.toolCallId);
      }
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

    const model = await resolveModel(sessionPath, ctx, event.toolCallId);
    const acceptedCalls: MutatingCall[] = [];

    for (const call of mutatingCalls) {
      const ok = await runCheckpoint({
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
      if (ok) acceptedCalls.push(call);
    }

    if (acceptedCalls.length > 0) {
      pendingCalls.set(event.toolCallId, { model, calls: acceptedCalls });
    } else {
      pendingCalls.delete(event.toolCallId);
    }
  });

  pi.on('tool_result', async (event, ctx) => {
    // Bash tool result path
    if (pendingBashCalls.has(event.toolCallId)) {
      const pendingModel = pendingBashCalls.get(event.toolCallId) ?? '';
      pendingBashCalls.delete(event.toolCallId);
      if (event.isError) return;
      const sessionPath = ctx.sessionManager.getSessionFile();
      if (!sessionPath) return;
      const sessionId = await resolveSessionId(sessionPath, ctx);
      if (!sessionId) return;
      const model = pendingModel || (await resolveModel(sessionPath, ctx, event.toolCallId));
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

    const pending = pendingCalls.get(event.toolCallId);
    pendingCalls.delete(event.toolCallId);
    if (!pending || pending.calls.length === 0) return;
    const mutatingCalls = pending.calls;

    const rootCache = new Map<string, string | null>();
    const canonicalCache = new Map<string, string | null>();
    const isBuiltinEdit = mutatingCalls[0].isBuiltinEdit;
    const resultFilter = isBuiltinEdit
      ? inspectEditResult(
          ctx.cwd,
          (event as { input?: unknown }).input,
          (event as { details?: unknown }).details,
          rootCache,
          canonicalCache,
        )
      : { skipAll: false };
    if (resultFilter.skipAll) return;

    const sessionPath = ctx.sessionManager.getSessionFile();
    if (!sessionPath) return;

    const sessionId = await resolveSessionId(sessionPath, ctx);
    if (!sessionId) return;

    const model = pending.model || (await resolveModel(sessionPath, ctx, event.toolCallId));

    for (const call of mutatingCalls) {
      const callRootCache = new Map<string, string | null>();
      const callCanonicalCache = new Map<string, string | null>();
      const safeFilepaths: string[] = [];
      const deletedOverrides: Record<string, string> = {};
      let hasDeletedOverrides = false;

      for (const { original, resolved, repoRoot } of call.entries) {
        if (resultFilter.confirmedPaths && !resultFilter.confirmedPaths.has(resolved)) {
          continue;
        }
        const isConfirmedDelete = Boolean(resultFilter.deletedPaths?.has(resolved));
        if (isConfirmedDelete && pathExistsOnDisk(resolved)) {
          continue;
        }
        const rechecked = resolveWorktreeFile(
          original,
          call.toolName === 'rename',
          false,
          callRootCache,
          callCanonicalCache,
        );
        if (rechecked?.repoRoot !== repoRoot || rechecked?.resolved !== resolved) {
          continue;
        }
        safeFilepaths.push(resolved);
        if (isConfirmedDelete) {
          deletedOverrides[resolved] = '';
          hasDeletedOverrides = true;
        }
      }
      if (safeFilepaths.length === 0) continue;
      await runCheckpoint({
        hook_event_name: 'after_edit',
        session_id: sessionId,
        session_path: sessionPath,
        cwd: ctx.cwd,
        model,
        tool_name: call.toolName,
        tool_name_raw: call.toolNameRaw,
        tool_use_id: event.toolCallId,
        edited_filepaths: safeFilepaths,
        ...(hasDeletedOverrides ? { dirty_files: deletedOverrides } : {}),
      });
    }
  });
}
