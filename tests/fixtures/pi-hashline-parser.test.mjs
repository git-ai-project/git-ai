import assert from "node:assert/strict"
import childProcess from "node:child_process"
import { EventEmitter } from "node:events"
import { mkdirSync, readFileSync, realpathSync, symlinkSync, writeFileSync } from "node:fs"
import { syncBuiltinESMExports } from "node:module"
import { homedir } from "node:os"
import { join, resolve } from "node:path"
import { PassThrough } from "node:stream"
import { pathToFileURL } from "node:url"

const [extensionPath, isolatedRoot, sessionPath] = process.argv.slice(2)
const spawnedPayloads = []
let mockExitCode = 0

childProcess.spawn = () => {
  const child = new EventEmitter()
  const stdin = new PassThrough()
  const chunks = []
  child.stdin = stdin
  child.stderr = new PassThrough()
  stdin.on("data", (chunk) => chunks.push(chunk.toString("utf8")))
  stdin.on("end", () => {
    const raw = chunks.join("")
    spawnedPayloads.push({ raw, payload: JSON.parse(raw) })
    queueMicrotask(() => child.emit("close", mockExitCode))
  })
  return child
}
syncBuiltinESMExports()
const { extractPatchFilepaths, default: extension } = await import(pathToFileURL(extensionPath).href)

const repoDir = join(isolatedRoot, "repo")
const otherRepoDir = join(isolatedRoot, "other-repo")
const outsideDir = join(isolatedRoot, "outside")
mkdirSync(join(repoDir, ".git"), { recursive: true })
writeFileSync(join(repoDir, ".git", "HEAD"), "ref: refs/heads/main\n")
mkdirSync(join(otherRepoDir, ".git"), { recursive: true })
writeFileSync(join(otherRepoDir, ".git", "HEAD"), "ref: refs/heads/main\n")
mkdirSync(outsideDir, { recursive: true })

const cwd = repoDir
const realRepoDir = realpathSync.native(repoDir)
const realOtherRepoDir = realpathSync.native(otherRepoDir)
const p = (rel) => resolve(cwd, rel)
const rp = (rel) => resolve(realRepoDir, rel)

// 1. Parser cases.
const parserCases = [
  { name: "legacy object has no hashline targets", input: { path: "legacy.txt" }, expected: [] },
  { name: "non-patch JSON array returns empty", input: { path: "legacy.txt", input: '["foo", "bar"]' }, expected: [] },
  { name: "raw string patch", input: "[raw.txt#abcd]\nPUT >1:\n+line", expected: [p("raw.txt")] },
  { name: "object.input and _input fallback", input: { input: "[a.txt#1234]\nPUT >1:\n+a" }, expected: [p("a.txt")] },
  { name: "object._input when input null", input: { input: null, _input: "[u-a.txt#1234]\nPUT >1:\n+a\n[u-b.txt#5678]\nPUT >1:\n+b" }, expected: [p("u-a.txt"), p("u-b.txt")] },
  { name: "Begin/End/Abort envelopes", input: "*** Begin Patch\n[a.txt#1234]\nPUT >1:\n+a\n*** End Patch\n[ignored.txt#CAFE]\nPUT >1:\n+x", expected: [p("a.txt")] },
  { name: "Abort stops parsing", input: "*** Begin Patch\n[a.txt#1234]\nPUT >1:\n+a\n*** Abort\n[ignored.txt#CAFE]\nPUT >1:\n+x", expected: [p("a.txt")] },
  { name: "unbracketed Update/Add/Delete File headers", input: "*** Begin Patch\n*** Update File: upd.txt\n+a\n*** Add File: add.txt\n+b\n*** Delete File: del.txt\n*** End Patch", expected: [p("upd.txt"), p("add.txt"), p("del.txt")] },
  { name: "bracketed Update File header + quoted spaces + ## filename", input: '[Update File: lbl.txt#1234]\nPUT >1:\n+a\n["spaced file.txt"#5678]\nPUT >1:\n+b\n[config##hostname.home#1a2b]\nPUT >1:\n+c', expected: [p("lbl.txt"), p("spaced file.txt"), p("config##hostname.home")] },
  { name: "plus-prefixed body lines do not forge headers or MV or End Patch", input: "[first.txt#ABCD]\nPUT >1:\n+[fake.txt#1234]\n+MV dst.txt\n+*** End Patch\n[second.txt#5678]\nPUT >1:\n+ok", expected: [p("first.txt"), p("second.txt")] },
  { name: "empty sections and #/#AUTO placeholders skipped", input: "[empty.txt#ABCD]\n \n[draft.ts#AUTO]\nPUT >1:\n+x\n[draft2.ts#]\nPUT >1:\n+y\n[real.ts#ABCD]\nPUT >1:\n+ok", expected: [p("real.ts")] },
  { name: "whole-file MV withheld fail-closed", input: "[a.txt#1234]\nPUT >1:\n+ai\n[src.txt#5678]\nMV dst.txt", expected: [] },
  { name: "CUT + register-backed PUT skipped while body PUT: tracked", input: "[cut.txt#1111]\nCUT 1.=1 @saved\n[paste1.txt#2222]\nPUT >$ @saved\n[paste2.txt#3333]\nPUT >$\n[append.txt#4444]\nPUT >$:\n+ok", expected: [p("cut.txt"), p("append.txt")] },
  { name: "mixed relative and unnormalized absolute paste veto merges", input: `[dst.txt#1111]\nPUT >1:\n+ai\n[${cwd}/./dst.txt#2222]\nPUT >$ @saved`, expected: [] },
  { name: "OMP patch path prefixes decoded while literal colons and @scope preserved", input: `[:./a.txt#1234]\nPUT >1:\n+a\n[@./b.txt#5678]\nPUT >1:\n+b\n[~/home-file.txt#9012]\nPUT >1:\n+h\n[report:2026.txt#1111]\nPUT >1:\n+r\n[@scope/pkg.ts#2222]\nPUT >1:\n+s`, expected: [p("a.txt"), p("b.txt"), resolve(homedir(), "home-file.txt"), p("report:2026.txt"), p("@scope/pkg.ts")] },
  { name: "indented *** End Patch inside body does not truncate later section", input: "[first.txt#ABCD]\nPUT >1:\n  *** End Patch\n[second.txt#5678]\nPUT >1:\n+ok", expected: [p("first.txt"), p("second.txt")] },
  { name: "bracketed [*** Begin Patch] + [*** Update File:] and [*** End Patch] markers", input: "[*** Begin Patch] [*** Update File: notes.txt#ABCD]\nPUT >1:\n+ok\n[*** End Patch]\n[ignored.txt#CAFE]\nPUT >1:\n+no", expected: [p("notes.txt")] },
]
for (const tc of parserCases) {
  assert.deepEqual(extractPatchFilepaths(cwd, tc.input), tc.expected, tc.name)
}

// 2. Lifecycle, overrides, session/model resolution, and untagged register paste.
const handlers = new Map()
extension({ on(name, handler) { handlers.set(name, handler) } })
const ctx = {
  cwd,
  model: { id: "live-model" },
  sessionManager: { getSessionFile: () => sessionPath, getSessionId: () => "live-session-1" },
}
async function runTool(toolName, toolCallId, input, details = {}, customCtx = ctx, hookMap = handlers) {
  await hookMap.get("tool_call")({ toolName, toolCallId, input }, customCtx)
  await hookMap.get("tool_result")({ toolName, toolCallId, input, isError: false, content: [], details }, customCtx)
}

await runTool("bash", "bash-ignored", { command: "echo hi" })
assert.equal(spawnedPayloads.length, 0, "override bash=ignore must suppress checkpoints")

writeFileSync(join(cwd, "custom.ts"), "export const a = 1\n")
await runTool("custom_editor", "custom-1", { target: "custom.ts" })
assert.equal(spawnedPayloads.length, 2)
assert.equal(spawnedPayloads[0].payload.tool_name, "edit")
assert.equal(spawnedPayloads[0].payload.tool_name_raw, "custom_editor")
assert.equal(spawnedPayloads[0].payload.session_id, "live-session-1")
for (const { raw, payload } of spawnedPayloads) {
  assert.equal("tool_input" in payload, false)
  assert.equal("tool_result" in payload, false)
  assert.equal(raw.includes("custom_editor"), true)
}
spawnedPayloads.length = 0

let entriesCalls = 0
const lazyBranchCtx = {
  cwd,
  model: { id: "model-c" },
  sessionManager: {
    getSessionFile: () => join(isolatedRoot, "nonexistent.jsonl"),
    getSessionId: () => "pi-session-123",
    getBranch: () => [{ type: "message", message: { role: "assistant", model: "model-a", content: [{ type: "toolCall", id: "resumed-1" }] } }],
    getEntries: () => { entriesCalls += 1; throw new Error("getEntries must not run on branch hit") },
  },
}
await runTool("edit", "resumed-1", { path: "custom.ts" }, {}, lazyBranchCtx)
assert.equal(entriesCalls, 0)
assert.equal(spawnedPayloads[0].payload.model, "model-a")
assert.equal(spawnedPayloads[1].payload.model, "model-a")
spawnedPayloads.length = 0

const switchCtx = { cwd, model: { id: "model-a" }, sessionManager: ctx.sessionManager }
await handlers.get("tool_call")({ toolName: "edit", toolCallId: "edit-switch", input: { path: "custom.ts" } }, switchCtx)
switchCtx.model = { id: "model-b" }
await handlers.get("tool_result")({ toolName: "edit", toolCallId: "edit-switch", isError: false, content: [], details: {} }, switchCtx)
assert.equal(spawnedPayloads[0].payload.model, "model-a")
assert.equal(spawnedPayloads[1].payload.model, "model-a")
spawnedPayloads.length = 0

// Duplicate tool_result and isError must not emit duplicate or after_edit checkpoints.
await handlers.get("tool_result")({ toolName: "edit", toolCallId: "edit-switch", isError: false, content: [], details: {} }, switchCtx)
assert.equal(spawnedPayloads.length, 0)
await handlers.get("tool_call")({ toolName: "edit", toolCallId: "err-call", input: { path: "custom.ts" } }, ctx)
await handlers.get("tool_result")({ toolName: "edit", toolCallId: "err-call", isError: true, content: [], details: {} }, ctx)
assert.equal(spawnedPayloads.length, 1)
assert.equal(spawnedPayloads[0].payload.hook_event_name, "before_edit")
spawnedPayloads.length = 0

mockExitCode = 1
await runTool("edit", "before-fail", { path: "custom.ts" })
mockExitCode = 0
assert.equal(spawnedPayloads.length, 1, "failed before_edit must suppress after_edit")
assert.equal(spawnedPayloads[0].payload.hook_event_name, "before_edit")
spawnedPayloads.length = 0

await runTool("edit", "untagged-reg-paste", { path: "custom.ts", input: "[custom.ts]\nPUT >$ @r" })
assert.equal(spawnedPayloads.length, 0)

// Same-name edit override and bash model preservation when bash is not ignored.
const overridePath = join(isolatedRoot, ".pi", "agent", "git-ai.override.json")
const origOverride = readFileSync(overridePath, "utf8")
writeFileSync(
  overridePath,
  JSON.stringify({
    version: 1,
    tools: {
      edit: { kind: "mutating", canonical: "edit", filepath_fields: ["target"] },
    },
  }),
)
const freshHandlers = new Map()
extension({ on(name, handler) { freshHandlers.set(name, handler) } })
writeFileSync(join(cwd, "override-target.ts"), "target\n")
writeFileSync(join(cwd, "ignored-patch.ts"), "ignored\n")
await runTool(
  "edit",
  "same-name-edit-override",
  { target: "override-target.ts", input: "[ignored-patch.ts#ABCD]\nPUT 1.=1:\n+x" },
  {},
  ctx,
  freshHandlers,
)
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("override-target.ts")])
spawnedPayloads.length = 0

const bashSwitchCtx = { cwd, model: { id: "model-a" }, sessionManager: ctx.sessionManager }
await freshHandlers.get("tool_call")({ toolName: "bash", toolCallId: "bash-switch", input: { command: "true" } }, bashSwitchCtx)
bashSwitchCtx.model = { id: "model-b" }
await freshHandlers.get("tool_result")({ toolName: "bash", toolCallId: "bash-switch", isError: false, content: [], details: {} }, bashSwitchCtx)
assert.equal(spawnedPayloads.length, 2)
assert.equal(spawnedPayloads[0].payload.model, "model-a")
assert.equal(spawnedPayloads[1].payload.model, "model-a")
spawnedPayloads.length = 0
writeFileSync(overridePath, origOverride)

// 3. details filtering: no-op, pathless no-op/delete, diffOmitted, move/sourcePath, and op: "delete".
for (const [id, details, expected] of [
  ["noop", { diff: "", op: "update", oldText: "a", newText: "a", path: "custom.ts" }, 1],
  ["noop-pathless", { diff: "", op: "update" }, 1],
  ["diff-omitted", { diff: "", diffOmitted: true, op: "update", path: "custom.ts" }, 2],
  ["move-details", { path: "custom.ts", move: "custom.ts", sourcePath: "other.ts", diff: "-a\n+b" }, 1],
]) {
  await runTool("edit", id, "[custom.ts#ABCD]\nPUT 1.=1:\n+x", details)
  assert.equal(spawnedPayloads.length, expected, id)
  spawnedPayloads.length = 0
}

await runTool("edit", "delete-pathless", "[deleted-absent.txt#AAAA]\nPUT >1:\n+x", { op: "delete", diff: "-x\n" })
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("deleted-absent.txt")])
assert.deepEqual(spawnedPayloads[1].payload.dirty_files, { [rp("deleted-absent.txt")]: "" })
spawnedPayloads.length = 0

const delAbsent = join(cwd, "deleted-absent.txt")
const delPresent = join(cwd, "deleted-present.txt")
const keepFile = join(cwd, "keep.txt")
writeFileSync(delPresent, "still here\n")
writeFileSync(keepFile, "new\n")
await handlers.get("tool_call")(
  { toolName: "edit", toolCallId: "del-batch", input: "[deleted-absent.txt#AAAA]\nPUT >1:\n+x\n[deleted-present.txt#BBBB]\nPUT >1:\n+y\n[keep.txt#CCCC]\nPUT >1:\n+z" },
  ctx,
)
await handlers.get("tool_result")(
  {
    toolName: "edit",
    toolCallId: "del-batch",
    isError: false,
    content: [],
    details: {
      results: [
        { path: "deleted-absent.txt", op: "delete", diff: "-old\n" },
        { path: "deleted-present.txt", op: "delete", diff: "-old\n" },
        { path: "keep.txt", op: "update", diff: "-old\n+new\n" },
      ],
    },
  },
  ctx,
)
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("deleted-absent.txt"), rp("keep.txt")])
assert.deepEqual(spawnedPayloads[1].payload.dirty_files, { [rp("deleted-absent.txt")]: "" })
spawnedPayloads.length = 0

// 4. Worktree isolation, submodules, and Unix symlink/FIFO filtering.
const outsideFile = join(outsideDir, "outside.txt")
const otherRepoFile = join(otherRepoDir, "other.txt")
writeFileSync(outsideFile, "outside\n")
writeFileSync(otherRepoFile, "other\n")
await runTool("edit", "multi-repo", `[${outsideFile}#AAAA]\nPUT >1:\n+o\n[.git/HEAD#BBBB]\nPUT >1:\n+g\n[custom.ts#CCCC]\nPUT >1:\n+i\n[${otherRepoFile}#DDDD]\nPUT >1:\n+r`)
assert.equal(spawnedPayloads.length, 4)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("custom.ts")])
assert.deepEqual(spawnedPayloads[1].payload.will_edit_filepaths, [resolve(realOtherRepoDir, "other.txt")])
spawnedPayloads.length = 0

const submodDir = join(cwd, "submod")
mkdirSync(submodDir, { recursive: true })
writeFileSync(join(submodDir, ".git"), "gitdir: ../.git/modules/submod\n")
writeFileSync(join(submodDir, "sub.ts"), "sub\n")
await runTool("edit", "submodule", "[submod/sub.ts#ABCD]\nPUT 1.=1:\n+sub2")
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("submod/sub.ts")])
spawnedPayloads.length = 0

if (process.platform !== "win32") {
  symlinkSync(outsideFile, join(cwd, "escape-link.txt"))
  await runTool("edit", "escape-symlink", "[escape-link.txt#1111]\nPUT >1:\n+escape")
  assert.equal(spawnedPayloads.length, 0)

  const inRepoMeta = join(isolatedRoot, "in-repo-git-meta")
  mkdirSync(join(inRepoMeta, "metadata"), { recursive: true })
  writeFileSync(join(inRepoMeta, "metadata", "HEAD"), "ref: refs/heads/main\n")
  writeFileSync(join(inRepoMeta, "metadata", "config"), "[core]\n")
  symlinkSync("metadata", join(inRepoMeta, ".git"))
  const trackedMetaFile = join(inRepoMeta, "tracked.ts")
  writeFileSync(trackedMetaFile, "ok\n")
  await runTool("edit", "symlink-git-tracked", `[${trackedMetaFile}#ABCD]\nPUT 1.=1:\n+ok2`)
  assert.equal(spawnedPayloads.length, 2)
  spawnedPayloads.length = 0
  await runTool("edit", "symlink-git-config", `[${join(inRepoMeta, ".git", "config")}#ABCD]\nPUT 1.=1:\n+x`)
  await runTool("edit", "symlink-git-metadata", `[${join(inRepoMeta, "metadata", "config")}#ABCD]\nPUT 1.=1:\n+x`)
  assert.equal(spawnedPayloads.length, 0)

  const fifoPath = join(cwd, "events.pipe")
  assert.equal(childProcess.spawnSync("mkfifo", [fifoPath]).status, 0)
  await runTool("write", "dir-target", { path: cwd })
  await runTool("write", "fifo-target", { path: fifoPath })
  assert.equal(spawnedPayloads.length, 0)

  symlinkSync("custom.ts", join(cwd, "custom-alias.ts"))
  await runTool("edit", "symlink-register-veto", "[custom.ts#ABCD]\nPUT 1.=1:\n+x\n[custom-alias.ts#1234]\nPUT >$ @r")
  assert.equal(spawnedPayloads.length, 0)
}
