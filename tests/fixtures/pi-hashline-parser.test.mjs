import assert from "node:assert/strict"
import childProcess from "node:child_process"
import { EventEmitter } from "node:events"
import { linkSync, mkdirSync, symlinkSync, writeFileSync } from "node:fs"
import { syncBuiltinESMExports } from "node:module"
import { homedir } from "node:os"
import { join, resolve } from "node:path"
import { PassThrough } from "node:stream"
import { pathToFileURL } from "node:url"

const [extensionPath, cwd, sessionPath] = process.argv.slice(2)
const spawnedPayloads = []
let mockBeforeReceipt = null

const origSpawn = childProcess.spawn
childProcess.spawn = (command, args, options) => {
  const child = new EventEmitter()
  const stdin = new PassThrough()
  const stdout = new PassThrough()
  child.stdin = stdin
  child.stdout = stdout
  const chunks = []
  stdin.on("data", (chunk) => chunks.push(chunk.toString("utf8")))
  stdin.on("end", () => {
    const raw = chunks.join("")
    const payload = JSON.parse(raw)
    spawnedPayloads.push({ raw, payload, env: options?.env })
    if (options?.env?.GIT_AI_CHECKPOINT_RECEIPT === "1") {
      const paths = mockBeforeReceipt ?? payload.will_edit_filepaths ?? []
      stdout.end(`checkpoint_captured_paths=${JSON.stringify(paths)}\n`)
    } else {
      stdout.end()
    }
    queueMicrotask(() => child.emit("close", 0))
  })
  return child
}
syncBuiltinESMExports()
const { extractPatchFilepaths, default: extension } = await import(pathToFileURL(extensionPath).href)

const p = (rel) => resolve(cwd, rel)

// Set up cross-platform hard-link alias (works on POSIX and Windows NTFS without symlink privileges)
// plus Unix symlink/dangling-symlink aliases for filesystem-identity MV exclusion tests.
const realDir = join(cwd, "real-dir")
mkdirSync(realDir, { recursive: true })
const hardSrc = join(realDir, "hard-src.txt")
const hardAlias = join(cwd, "hard-alias.txt")
writeFileSync(hardSrc, "human hardlink\n")
linkSync(hardSrc, hardAlias)

let aliasMoveCases = [
  {
    name: "hard-link alias excluded by volume/device+inode identity (cross-platform)",
    input: [
      "[hard-alias.txt#ABCD]",
      "PUT >1:",
      "+ai",
      "[real-dir/hard-src.txt#1234]",
      "MV moved-hard.txt",
    ].join("\n"),
    expected: [],
  },
]
if (process.platform !== "win32") {
  const aliasDir = join(cwd, "alias-dir")
  const nestedSub = join(cwd, "nested-sub")
  mkdirSync(nestedSub, { recursive: true })
  writeFileSync(join(realDir, "out.txt"), "human\n")
  symlinkSync(realDir, aliasDir)
  symlinkSync(realDir, join(nestedSub, "alias-dir"))
  symlinkSync("missing-dst.txt", join(cwd, "dangling-alias.txt"))
  symlinkSync("../missing-parent-dst.txt", join(realDir, "dangling-parent.txt"))
  symlinkSync("nonexistent-dir", join(cwd, "dangling-dir"))
  mkdirSync(join(realDir, "sub"), { recursive: true })
  symlinkSync("real-dir/sub", join(cwd, "jump"))
  symlinkSync("jump/../future", join(cwd, "jump-alias"))
  symlinkSync("real-dir", join(cwd, "a\\b"))
  symlinkSync("a\\b", join(cwd, "bs-public"))
  aliasMoveCases.push(
    {
      name: "symlink alias destination excluded by physical identity",
      input: [
        "[real-dir/out.txt#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV alias-dir/out.txt",
      ].join("\n"),
      expected: [],
    },
    {
      name: "dangling symlink alias excluded by resolved target identity",
      input: [
        "[dangling-alias.txt#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV missing-dst.txt",
      ].join("\n"),
      expected: [],
    },
    {
      name: "dangling relative symlink inside symlinked dir resolves against physical parent",
      input: [
        "[nested-sub/alias-dir/dangling-parent.txt#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV missing-parent-dst.txt",
      ].join("\n"),
      expected: [],
    },
    {
      name: "dangling symlink in parent component excluded by resolved target identity",
      input: [
        "[dangling-dir/sub/dst.txt#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV nonexistent-dir/sub/dst.txt",
      ].join("\n"),
      expected: [],
    },
    {
      name: "dangling symlink targeting intervening-symlink/.. resolves physical parent",
      input: [
        "[jump-alias/dst.txt#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV real-dir/future/dst.txt",
      ].join("\n"),
      expected: [],
    },
    {
      name: "POSIX symlink literally containing backslash resolves without splitting",
      input: [
        "[real-dir/bs-missing.txt#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV bs-public/bs-missing.txt",
      ].join("\n"),
      expected: [],
    },
    {
      name: "POSIX MV:dst excludes literal :dst destination",
      input: [
        "[:dst#ABCD]",
        "PUT >1:",
        "+ai",
        "[src.txt#1234]",
        "MV:dst",
      ].join("\n"),
      expected: [],
    },
  )
}

const cases = [
  {
    name: "raw string with lowercase hex",
    input: "[raw.txt#abcd]\nPUT >1:\n+line",
    expected: [p("raw.txt")],
  },
  {
    name: "wrapped input with BOM, # in filename, quotes, apostrophe, and Unicode trailing ws",
    input: {
      input: [
        "\uFEFF[ *** Begin Patch ]",
        '["dir/my file.txt" #1a2B ]\u0085\t',
        "PUT >1:",
        "+hello",
        "[config##hostname.home#9f0e] \t",
        "PUT >1:",
        "+world",
        "['tis.txt#CAFE]",
        "PUT >1:",
        "+apostrophe",
        "[app/[slug]/page.tsx#cafe]",
        "PUT >1:",
        "+route",
        "*** End Patch",
      ].join("\r\n"),
    },
    expected: [
      p("dir/my file.txt"),
      p("config##hostname.home"),
      p("'tis.txt"),
      p("app/[slug]/page.tsx"),
    ],
  },
  {
    name: "bracketed Begin Patch prefix and case-insensitive apply_patch recovery",
    input: "[*** Begin Patch] [*** update file: recovered.txt#1234]\nPUT >1:\n+ok",
    expected: [p("recovered.txt")],
  },
  {
    name: "stops at standalone bracketed End Patch and Abort",
    input: "[kept.txt#abcd]\nPUT >1:\n+ok\n[ *** End Patch ]\n[after-end.txt#CAFE]\nPUT >1:\n+no",
    expected: [p("kept.txt")],
  },
  {
    name: "stops at *** Abort",
    input: "[kept.txt#abcd]\nPUT >1:\n+ok\n*** Abort\n[after-abort.txt#CAFE]\nPUT >1:\n+no",
    expected: [p("kept.txt")],
  },
  {
    name: "native unwrap continues when bracketed End Patch has trailing header",
    input: "[*** End Patch] [after.txt#ABCD]\nPUT >1:\n+ok",
    expected: [p("after.txt")],
  },
  {
    name: "body lines (including + rows and wrapped MV lookalike) are not misclassified",
    input: [
      "[body.txt#abcd]",
      "PUT >1:",
      "+[fake.txt#CAFE]",
      "+MV fake-dest.txt",
      "[*** Begin Patch] MV not-a-move.txt",
      "  *** End Patch",
      "[second.txt#1234]",
      "PUT >1:",
      "+still parsed",
    ].join("\n"),
    expected: [p("body.txt"), p("second.txt")],
  },
  {
    name: "empty tagged and hashless sections do not leak into preceding section",
    input: "[a.txt#CAFE]\n[empty]\n[b.txt#D00D]\nPUT >$:\n+x",
    expected: [p("b.txt")],
  },
  {
    name: "initial hashless section coalesces with later tagged section for MV exclusion",
    input: "[a.txt]\nMV b.txt\n[a.txt#CAFE]\nPUT >1:\n+x\n[b.txt#D00D]\nPUT >1:\n+y",
    expected: [],
  },
  {
    name: "orphan closing bracket header is rejected",
    input: "[Foo] [bar.txt#ABCD]\nPUT >1:\n+no",
    expected: [],
  },
  {
    name: "MV source and destination omitted fail-closed (space and colon forms)",
    input: [
      "[src1.txt#ABCD]",
      'MV "dst 1.txt"',
      "[src2.txt#ABCD]",
      "MV:./dst2.txt",
      "[edited.txt#1234]",
      "PUT >1:",
      "+ok",
    ].join("\n"),
    expected: [p("edited.txt")],
  },
  {
    name: "unresolved MV destination withholds entire patch fail-closed",
    input: [
      "[src.txt#ABCD]",
      "MV file://remote-host/dst.txt",
      "[edited.txt#1234]",
      "PUT >1:",
      "+ok",
    ].join("\n"),
    expected: [],
  },
  {
    name: "local file:// URLs preserve literal #; remote authorities and opaque schemes rejected",
    input: [
      "[~/home-file.txt#ABCD]",
      "PUT >1:",
      "+ok",
      `[${pathToFileURL(p("url#hash.txt")).href.replace("%23", "#")}#ABCD]`,
      "PUT >1:",
      "+ok",
      "[file://bad-host-only/path.txt#ABCD]",
      "PUT >1:",
      "+ignored",
      "[file:////server/share/unc.txt#ABCD]",
      "PUT >1:",
      "+ignored",
      "[file:///%5Cserver/share/unc.txt#ABCD]",
      "PUT >1:",
      "+ignored",
      "[file://%zz#ABCD]",
      "PUT >1:",
      "+ignored",
      "[agent://Main#ABCD]",
      "PUT >1:",
      "+ignored",
      "[data:text/plain,hello#ABCD]",
      "PUT >1:",
      "+ignored",
    ].join("\n"),
    expected: [join(homedir(), "home-file.txt"), p("url#hash.txt")],
  },
  {
    name: "Windows drive-letter paths are not rejected as URI schemes",
    input: "[C:\\repo\\file.ts#ABCD]\nPUT >1:\n+ok\n[C:/repo/other.ts#1234]\nPUT >1:\n+ok",
    expected: process.platform === "win32"
      ? [resolve("C:\\repo\\file.ts"), resolve("C:/repo/other.ts")]
      : [p("C:\\repo\\file.ts"), p("C:/repo/other.ts")],
  },
  {
    name: "move-bearing patch exceeding identity probe budget is vetoed fail-closed",
    input: [
      "[src.txt#ABCD]",
      "MV dst.txt",
      ...Array.from({ length: 4005 }, (_, i) => `[file-${i}.txt#1234]\nPUT >1:\n+x`),
    ].join("\n"),
    expected: [],
  },
  {
    name: "non-patch payloads and bare JSON arrays return empty",
    input: { path: "legacy.txt", input: '["foo", "bar"]' },
    expected: [],
  },
  ...aliasMoveCases,
]

for (const tc of cases) {
  assert.deepEqual(extractPatchFilepaths(cwd, tc.input), tc.expected, tc.name)
}

// Exercise extension hooks: bash ignore, direct-field + patch veto, privacy contract, and receipt intersection.
const handlers = new Map()
extension({ on(name, handler) { handlers.set(name, handler) } })
const ctx = {
  cwd,
  model: { id: "live-model" },
  sessionManager: { getSessionFile: () => sessionPath, getSessionId: () => "live-session-1" },
}

// 1. Documented `bash: { kind: "ignore" }` skips bash checkpoints completely.
await handlers.get("tool_call")(
  { toolName: "bash", toolCallId: "bash-ignored", input: { command: "echo hi" } },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "bash", toolCallId: "bash-ignored", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 0, "ignored bash tool must not invoke git-ai checkpoint")

// 2. Direct filepath field cannot bypass MV exclusion when input is a recognized move patch
//    (including same-line bracketed Begin Patch + hashless source header).
await handlers.get("tool_call")(
  { toolName: "edit", toolCallId: "direct-mv-veto", input: { path: "dst.txt", input: "[src.txt#CAFE]\nMV dst.txt" } },
  ctx,
)
await handlers.get("tool_call")(
  {
    toolName: "edit",
    toolCallId: "direct-mv-veto-begin-same-line",
    input: { path: "dst.txt", input: "[*** Begin Patch] [src.txt]\nMV dst.txt" },
  },
  ctx,
)
await handlers.get("tool_call")(
  {
    toolName: "edit",
    toolCallId: "direct-over-budget-preflight",
    input: {
      path: "extra.txt",
      input: [
        "[src.txt#ABCD]",
        "MV dst.txt",
        ...Array.from({ length: 3998 }, (_, i) => `[budget-${i}.txt#1234]\nPUT >1:\n+x`),
      ].join("\n"),
    },
  },
  ctx,
)
assert.equal(spawnedPayloads.length, 0, "direct path targeting an MV destination must be vetoed")

// 3. Direct editor with prose `input` mentioning a hashline example only tracks direct path.
await handlers.get("tool_call")(
  {
    toolName: "edit",
    toolCallId: "direct-prose",
    input: { path: "target.txt", input: "example:\n[unrelated.txt#CAFE]\nPUT >1:\n+SENTINEL_INPUT" },
  },
  ctx,
)
await handlers.get("tool_result")(
  {
    toolName: "edit",
    toolCallId: "direct-prose",
    isError: false,
    content: [{ type: "text", text: "SENTINEL_RESULT" }],
    details: { secret: "SENTINEL_DETAIL" },
  },
  ctx,
)
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [p("target.txt")])
assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [p("target.txt")])
assert.equal(spawnedPayloads[0].payload.session_id, "live-session-1")
assert.equal(spawnedPayloads[0].payload.model, "live-model")
for (const { raw, payload } of spawnedPayloads) {
  assert.equal("dirty_files" in payload, false, "dirty_files must not be serialized")
  assert.equal("tool_input" in payload, false, "tool_input must not be serialized")
  assert.equal("tool_result" in payload, false, "tool_result must not be serialized")
  assert.equal(raw.includes("SENTINEL_INPUT"), false)
  assert.equal(raw.includes("SENTINEL_RESULT"), false)
  assert.equal(raw.includes("SENTINEL_DETAIL"), false)
}

// 4. after_edit intersects with exact pre-captured receipt (omits skipped oversized files)
//    and preserves original patch file ordering even if the daemon receipt is reordered.
spawnedPayloads.length = 0
mockBeforeReceipt = [p("second.txt"), p("kept.txt")]
await handlers.get("tool_call")(
  {
    toolName: "edit",
    toolCallId: "receipt-intersect",
    input: "[kept.txt#ABCD]\nPUT >1:\n+a\n[oversized.txt#1234]\nPUT >1:\n+b\n[second.txt#5678]\nPUT >1:\n+c",
  },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "receipt-intersect", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [p("kept.txt"), p("oversized.txt"), p("second.txt")])
assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [p("kept.txt"), p("second.txt")])

// 5. Empty pre-checkpoint receipt suppresses after_edit completely.
spawnedPayloads.length = 0
mockBeforeReceipt = []
await handlers.get("tool_call")(
  { toolName: "edit", toolCallId: "receipt-empty", input: { path: "blocked.txt" } },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "receipt-empty", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 1, "after_edit must not run when before_edit captured nothing")
