import assert from "node:assert/strict"
import childProcess from "node:child_process"
import { EventEmitter } from "node:events"
import { mkdirSync, readFileSync, realpathSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs"
import { syncBuiltinESMExports } from "node:module"
import { homedir } from "node:os"
import { join, resolve } from "node:path"
import { PassThrough } from "node:stream"
import { pathToFileURL } from "node:url"

const [extensionPath, isolatedRoot, sessionPath] = process.argv.slice(2)
const spawnedPayloads = []
let mockExitCode = 0
let mockStderr = ""
let onSpawnPayload = null

childProcess.spawn = (command, args, options) => {
  const child = new EventEmitter()
  const stdin = new PassThrough()
  const stderr = new PassThrough()
  child.stdin = stdin
  child.stderr = stderr
  const chunks = []
  stdin.on("data", (chunk) => chunks.push(chunk.toString("utf8")))
  stdin.on("end", () => {
    const raw = chunks.join("")
    const payload = JSON.parse(raw)
    spawnedPayloads.push({ raw, payload, env: options?.env })
    if (onSpawnPayload) onSpawnPayload(payload)
    if (mockStderr) stderr.write(mockStderr)
    stderr.end()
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
    name: "_input fallback parses multi-file patch; present non-string input still wins",
    input: {
      _input: "[under-a.txt#1234]\nPUT >1:\n+a\n[under-b.txt#5678]\nPUT >1:\n+b",
      paths: ["under-a.txt", "under-b.txt"],
    },
    expected: [p("under-a.txt"), p("under-b.txt")],
  },
  {
    name: "present non-string input wins over _input (matching OMP stream_json.rs)",
    input: { input: null, _input: "[under-a.txt#1234]\nPUT >1:\n+a" },
    expected: [],
  },
  {
    name: "apply_patch header labels (with/without stars), recovered quotes, and double brackets",
    input: [
      "[*** Begin Patch] [*** update file: recovered.txt#1234]",
      "PUT >1:",
      "+ok",
      "[Update File: README.md#ABCD]",
      "PUT >1:",
      "+starless-update",
      "[Add File: added.txt#1234]",
      "PUT >1:",
      "+starless-add",
      "[Delete File: deleted.txt#5678]",
      "PUT >1:",
      "+starless-delete",
      "[Move to: moved.txt#9012]",
      "PUT >1:",
      "+starless-move",
      "[Update: shorthand.txt#CAFE]",
      "PUT >1:",
      "+shorthand",
      "[* Update File: one-star.txt#BEEF]",
      "PUT >1:",
      "+one-star",
      "[Update File: *** after-label.txt#D00D]",
      "PUT >1:",
      "+after-label",
      '[ *** Update File: "recovered-quoted.txt"#1234 ]',
      "PUT >1:",
      "+recovered-quoted",
      "[*** Update File: :./label-colon.txt#1234]",
      "PUT >1:",
      "+label-colon",
      "[[notes]#ABCD]",
      "PUT >1:",
      "+double-bracket",
      "[update_notes.md#ABCD]",
      "PUT >1:",
      "+keep-underscore",
      "[add/file.ts#1234]",
      "PUT >1:",
      "+keep-dir",
      "[move/to/file.ts#5678]",
      "PUT >1:",
      "+keep-nested",
    ].join("\n"),
    expected: [
      p("recovered.txt"),
      p("README.md"),
      p("added.txt"),
      p("deleted.txt"),
      p("moved.txt"),
      p("shorthand.txt"),
      p("one-star.txt"),
      p("after-label.txt"),
      p("recovered-quoted.txt"),
      p("label-colon.txt"),
      p("notes"),
      p("update_notes.md"),
      p("add/file.ts"),
      p("move/to/file.ts"),
    ],
  },
  {
    name: "stops at standalone bracketed End Patch and *** Abort",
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
    name: "body lines (+ rows, wrapped MV lookalike, indented End Patch) are not misclassified",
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
    name: "empty tagged/hashless sections and orphan brackets do not leak",
    input: "[a.txt#CAFE]\n[empty]\n[Foo] [bar.txt#ABCD]\nPUT >1:\n+no\n[b.txt#D00D]\nPUT >$:\n+x",
    expected: [p("b.txt")],
  },
  {
    name: "leading empty #AUTO or bare # placeholder section does not break subsequent tagged edits",
    input: "[draft.ts#AUTO]\n[real.ts#ABCD]\nPUT >1:\n+ok",
    expected: [p("real.ts")],
  },
  {
    name: "leading empty bare # placeholder section does not break subsequent tagged edits",
    input: "[draft.ts#]\n[real.ts#ABCD]\nPUT >1:\n+ok",
    expected: [p("real.ts")],
  },
  {
    name: "middle empty #AUTO or bare # placeholder section does not leak into preceding empty tagged section",
    input: "[unused.ts#ABCD]\n[draft.ts#AUTO]\n[draft2.ts#]\n[real.ts#1234]\nPUT >1:\n+ok",
    expected: [p("real.ts")],
  },
  {
    name: "whole-patch MV fail-closed withholds all sections regardless of operand spelling",
    input: "[./ dst.txt#1234]\nPUT 1.=1:\n+ai\n[src.txt#5678]\nMV \" dst.txt\"\n[edited.txt#9012]\nPUT >1:\n+ok",
    expected: [],
  },
  {
    name: "whole-patch MV fail-closed for colon, bracketed, file://localhost, and untagged MV sections",
    input: "[a.txt]\nMV:./dst.txt\n[b.txt#CAFE]\nPUT >1:\n+ok",
    expected: [],
  },
  {
    name: "whole-patch MV fail-closed for MV file://localhost/... and MV [ dst.txt]",
    input: "[localhost/dst.txt#ABCD]\nPUT >1:\n+ai\n[src.txt#5678]\nMV file://localhost/dst.txt",
    expected: [],
  },
  {
    name: "register-backed PUT pastes skip only paste target files while body-backed PUT: and literal +PUT stay tracked",
    input: [
      "[cut-src.txt#1111]",
      "CUT 1.=1 @saved",
      "[paste-named.txt#2222]",
      "PUT >$ @saved",
      "[paste-anon.txt#3333]",
      "PUT >$",
      "[paste-span.txt#4444]",
      "PUT 1.=2 @saved",
      "[paste-mixed.txt#5555]",
      "PUT 1.=1:",
      "+ai line",
      "[./paste-mixed.txt#5555]",
      "PUT <1 @saved",
      "[normal-append.txt#6666]",
      "PUT >$:",
      "+ai appended",
      "+PUT >$ @saved",
    ].join("\n"),
    expected: [p("cut-src.txt"), p("normal-append.txt")],
  },
  {
    name: "conditional leading colon/at prefixes, tilde expansion, and Unicode space folding match OMP",
    input: [
      `[@${p("at-header.txt")}#ABCD]`,
      "PUT >1:",
      "+ok",
      "[@scope/pkg.ts#1234]",
      "PUT >1:",
      "+scoped",
      "[@./at-dot.ts#1235]",
      "PUT >1:",
      "+at-dot",
      "[@../at-dotdot.ts#1236]",
      "PUT >1:",
      "+at-dotdot",
      "[@~/at-home.ts#1237]",
      "PUT >1:",
      "+at-home",
      "[:./src/main.rs#ABCD]",
      "PUT >1:",
      "+colon-dot",
      "[:../sibling.rs#1234]",
      "PUT >1:",
      "+colon-dotdot",
      `[:${p("abs-colon.rs")}#5678]`,
      "PUT >1:",
      "+colon-abs",
      "[:~#9011]",
      "PUT >1:",
      "+colon-home-root",
      "[:~/colon-home.rs#9012]",
      "PUT >1:",
      "+colon-home",
      "[:~\\colon-home-bs.rs#9013]",
      "PUT >1:",
      "+colon-home-bs",
      "[:~colon-home-bare.rs#9014]",
      "PUT >1:",
      "+colon-home-bare",
      "[~//abs-via-tilde.rs#9015]",
      "PUT >1:",
      "+tilde-double-slash",
      "[:@foo#9016]",
      "PUT >1:",
      "+colon-at-literal",
      "[@:foo#9017]",
      "PUT >1:",
      "+at-colon-literal",
      "[:literal-colon.txt#BEEF]",
      "PUT >1:",
      "+colon-literal",
      "[a\u00A0b.txt#5677]",
      "PUT >1:",
      "+nbsp",
      "[a\u1680b.txt#5678]",
      "PUT >1:",
      "+ogham",
    ].join("\n"),
    expected: [
      p("at-header.txt"),
      p("@scope/pkg.ts"),
      p("@./at-dot.ts"),
      p("@../at-dotdot.ts"),
      resolve(homedir(), "at-home.ts"),
      p("src/main.rs"),
      p("../sibling.rs"),
      p("abs-colon.rs"),
      homedir(),
      resolve(homedir(), "colon-home.rs"),
      resolve(homedir(), "colon-home-bs.rs"),
      resolve(homedir(), "colon-home-bare.rs"),
      resolve(homedir(), "/abs-via-tilde.rs"),
      p(":@foo"),
      p("@:foo"),
      p(":literal-colon.txt"),
      p("a b.txt"),
      p("a\u1680b.txt"),
    ],
  },
  {
    name: "hashline header strips @ before bare tilde",
    input: "[@~#1238]\nPUT >1:\n+at-home-root",
    expected: [homedir()],
  },
  {
    name: "local file:/// URLs preserve literal #; authority/UNC/internal URL schemes rejected",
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
      "[file://localhost/dst.txt#ABCD]",
      "PUT >1:",
      "+ignored-localhost",
      "[file:////server/share/unc.txt#ABCD]",
      "PUT >1:",
      "+ignored",
      "[file:///%5Cserver/share/unc.txt#ABCD]",
      "PUT >1:",
      "+ignored",
      "[file://%zz#ABCD]",
      "PUT >1:",
      "+ignored",
      "[file:/single-slash.txt#ABCD]",
      "PUT >1:",
      "+ignored",
      "[agent://Main#ABCD]",
      "PUT >1:",
      "+ignored",
      "[local:/notes.md#ABCD]",
      "PUT >1:",
      "+ignored",
      "[@local://notes.md#1234]",
      "PUT >1:",
      "+ignored",
      "[report:2026.txt#ABCD]",
      "PUT >1:",
      "+ok",
    ].join("\n"),
    expected: [resolve(homedir(), "home-file.txt"), p("url#hash.txt"), p("report:2026.txt")],
  },
  {
    name: "Windows drive-letter paths are not rejected as URI schemes",
    input: "[C:\\repo\\file.ts#ABCD]\nPUT >1:\n+ok\n[C:/repo/other.ts#1234]\nPUT >1:\n+ok",
    expected: process.platform === "win32"
      ? [resolve("C:\\repo\\file.ts"), resolve("C:/repo/other.ts")]
      : [p("C:\\repo\\file.ts"), p("C:/repo/other.ts")],
  },
  {
    name: "non-patch payloads and bare JSON arrays return empty",
    input: { path: "legacy.txt", input: '["foo", "bar"]' },
    expected: [],
  },
]

for (const tc of cases) {
  assert.deepEqual(extractPatchFilepaths(cwd, tc.input), tc.expected, tc.name)
}

// Exercise extension hooks: bash ignore, overrides, OMP event normalization, privacy contract,
// worktree/symlink isolation, caps, no-op suppression, and pre-edit failure gating.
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

// 2. Direct filepath fields on POSIX preserve literal colons/backslashes and forward tool_use_id.
if (process.platform !== "win32") {
  for (const [id, toolName, filePath] of [
    ["colon-direct", "edit", "report:2026.txt"],
    ["tilde-backslash-direct", "write", "~\\literal.txt"],
    ["colon-prefix-direct", "edit", ":./direct-colon.txt"],
  ]) {
    await handlers.get("tool_call")({ toolName, toolCallId: id, input: { path: filePath } }, ctx)
    await handlers.get("tool_result")(
      { toolName, toolCallId: id, isError: false, content: [], details: {} },
      ctx,
    )
    assert.equal(spawnedPayloads.length, 2)
    assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp(filePath)])
    assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp(filePath)])
    assert.equal(spawnedPayloads[0].payload.tool_use_id, id)
    spawnedPayloads.length = 0
  }
}

// 3. Custom tool override (`custom_editor`) and same-name `edit` override bypass built-in hashline parsing.
await handlers.get("tool_call")(
  {
    toolName: "custom_editor",
    toolCallId: "custom-edit-override",
    input: { target: "doc.md", input: "[src.txt#CAFE]\nMV doc.md" },
  },
  ctx,
)
await handlers.get("tool_result")(
  {
    toolName: "custom_editor",
    toolCallId: "custom-edit-override",
    isError: false,
    content: [],
    details: { path: "doc.md", diff: "" },
  },
  ctx,
)
assert.equal(spawnedPayloads.length, 2, "custom override returning { path, diff: '' } must still emit after_edit")
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("doc.md")])
assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("doc.md")])
spawnedPayloads.length = 0

{
  const overridePath = join(homedir(), ".pi", "agent", "git-ai.override.json")
  const originalOverride = readFileSync(overridePath, "utf8")
  try {
    const parsedOverride = JSON.parse(originalOverride)
    parsedOverride.tools.edit = { kind: "mutating", canonical: "edit", filepath_fields: ["target"] }
    writeFileSync(overridePath, JSON.stringify(parsedOverride))
    const editOverrideHandlers = new Map()
    extension({ on(name, handler) { editOverrideHandlers.set(name, handler) } })
    writeFileSync(join(cwd, "picked.txt"), "picked\n")
    writeFileSync(join(cwd, "audit.txt"), "audit\n")
    writeFileSync(join(cwd, "doc.md"), "doc\n")

    for (const [id, target, text] of [
      ["same-name-edit-prose", "picked.txt", "[audit.txt#ABCD]\nPUT >1:\n+x"],
      ["same-name-edit-mv", "doc.md", "[src.txt#CAFE]\nMV doc.md"],
    ]) {
      await editOverrideHandlers.get("tool_call")(
        { toolName: "edit", toolCallId: id, input: { target, input: text } },
        ctx,
      )
      await editOverrideHandlers.get("tool_result")(
        { toolName: "edit", toolCallId: id, isError: false, content: [], details: {} },
        ctx,
      )
      assert.equal(spawnedPayloads.length, 2)
      assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp(target)])
      assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp(target)])
      spawnedPayloads.length = 0
    }
  } finally {
    writeFileSync(overridePath, originalOverride)
  }
}

// 4. OMP-normalized events: derived `path` ignored on recognized patch, `_input` multi-file,
//    `@./` dir preserved, missing hashline target skipped, `REM` after_edit kept, no-op suppressed.
{
  writeFileSync(join(cwd, "omp-real.txt"), "real\n")
  if (process.platform !== "win32") {
    writeFileSync(join(cwd, "Update File: omp-real.txt"), "unrelated\n")
    await handlers.get("tool_call")(
      {
        toolName: "edit",
        toolCallId: "omp-derived-path-ignored",
        input: {
          path: "Update File: omp-real.txt",
          paths: ["Update File: omp-real.txt"],
          input: "[Update File: omp-real.txt#ABCD]\nPUT >1:\n+ai",
        },
      },
      ctx,
    )
    await handlers.get("tool_result")(
      { toolName: "edit", toolCallId: "omp-derived-path-ignored", isError: false, content: [], details: {} },
      ctx,
    )
    assert.equal(spawnedPayloads.length, 2)
    assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("omp-real.txt")])
    assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("omp-real.txt")])
    spawnedPayloads.length = 0

    mkdirSync(join(cwd, "@."), { recursive: true })
    writeFileSync(join(cwd, "@.", "atdot.ts"), "atdot\n")
    writeFileSync(join(cwd, "atdot.ts"), "root\n")
    await handlers.get("tool_call")(
      { toolName: "edit", toolCallId: "omp-at-dot-dir", input: "[@./atdot.ts#ABCD]\nPUT >1:\n+ai" },
      ctx,
    )
    await handlers.get("tool_result")(
      { toolName: "edit", toolCallId: "omp-at-dot-dir", isError: false, content: [], details: {} },
      ctx,
    )
    assert.equal(spawnedPayloads.length, 2)
    assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("@./atdot.ts")])
    spawnedPayloads.length = 0
  }

  // MV patch with direct `path` field (tagged, placeholder `#AUTO`, or hashless) must be withheld fail-closed.
  for (const [id, patchInput] of [
    ["mv-with-direct-path", "[src.txt#CAFE]\nMV omp-real.txt"],
    ["mv-placeholder-with-direct-path", "[src.txt#AUTO]\nMV omp-real.txt"],
    ["mv-hashless-with-direct-path", "[src.txt]\nMV omp-real.txt"],
    ["register-paste-with-direct-path", "[omp-real.txt#CAFE]\nPUT >$ @saved"],
    ["anon-register-paste-with-direct-path", "[omp-real.txt#CAFE]\nPUT >$"],
  ]) {
    await handlers.get("tool_call")(
      { toolName: "edit", toolCallId: id, input: { path: "omp-real.txt", input: patchInput } },
      ctx,
    )
    assert.equal(spawnedPayloads.length, 0, id)
  }

  // Normal body-backed `PUT >$:` is tracked while cross-repo `CUT` + `PUT >$ @saved` skips the paste target.
  const cutSrc = join(cwd, "cut-src-unit.txt")
  const pasteDst = join(otherRepoDir, "paste-dst-unit.txt")
  const normalAppend = join(otherRepoDir, "normal-append-unit.txt")
  writeFileSync(cutSrc, "human\n")
  writeFileSync(pasteDst, "base\n")
  writeFileSync(normalAppend, "base\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "cross-repo-cut-paste",
      input: [
        "[cut-src-unit.txt#1111]",
        "CUT 1.=1 @saved",
        `[${pasteDst}#2222]`,
        "PUT >$ @saved",
        `[${normalAppend}#3333]`,
        "PUT >$:",
        "+ai text",
      ].join("\n"),
    },
    ctx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "cross-repo-cut-paste", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 4)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("cut-src-unit.txt")])
  assert.deepEqual(spawnedPayloads[1].payload.will_edit_filepaths, [resolve(realOtherRepoDir, "normal-append-unit.txt")])
  assert.deepEqual(spawnedPayloads[2].payload.edited_filepaths, [rp("cut-src-unit.txt")])
  assert.deepEqual(spawnedPayloads[3].payload.edited_filepaths, [resolve(realOtherRepoDir, "normal-append-unit.txt")])
  spawnedPayloads.length = 0

  writeFileSync(join(cwd, "under-1.txt"), "one\n")
  writeFileSync(join(cwd, "under-2.txt"), "two\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "omp-underscore-input",
      input: {
        _input: "[under-1.txt#1234]\nPUT >1:\n+a\n[under-2.txt#5678]\nPUT >1:\n+b",
        paths: ["under-1.txt", "under-2.txt"],
      },
    },
    ctx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "omp-underscore-input", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("under-1.txt"), rp("under-2.txt")])
  spawnedPayloads.length = 0

  const missingRecovered = join(cwd, "missing-recovered.ts")
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "missing-hashline-target", input: "[missing-recovered.ts#ABCD]\nPUT >1:\n+ai" },
    ctx,
  )
  writeFileSync(missingRecovered, "// generated concurrently\n")
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "missing-hashline-target", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 0, "missing hashline target must not be checkpointed")

  const toDelete = join(cwd, "to-delete-rem.ts")
  writeFileSync(toDelete, "bye\n")
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "hashline-rem-existing", input: "[to-delete-rem.ts#ABCD]\nREM" },
    ctx,
  )
  unlinkSync(toDelete)
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "hashline-rem-existing", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("to-delete-rem.ts")])
  spawnedPayloads.length = 0

  // OMP single-file no-op (legacy op: undefined and native FileOp::Noop op: "update",
  // both unpruned and snapshotsPruned) suppresses after_edit; real updates (including
  // diffOmitted: true or oldText !== newText) emit after_edit.
  const noopFile = join(cwd, "noop-target.ts")
  writeFileSync(noopFile, "before\n")
  for (const [id, details, expectedCount] of [
    ["noop-in-memory", { diff: "", op: undefined, move: undefined, path: "noop-target.ts" }, 1],
    ["noop-json", JSON.parse(JSON.stringify({ diff: "", op: undefined, path: "noop-target.ts" })), 1],
    [
      "noop-native-update",
      { diff: "", op: "update", firstChangedLine: undefined, oldText: "before\n", newText: "before\n", path: "noop-target.ts" },
      1,
    ],
    [
      "noop-native-update-with-line",
      { diff: "", op: "update", firstChangedLine: 1, oldText: "before\n", newText: "before\n", path: "noop-target.ts" },
      1,
    ],
    [
      "noop-native-update-pruned",
      { diff: "", op: "update", firstChangedLine: 1, snapshotsPruned: true, path: "noop-target.ts" },
      1,
    ],
    [
      "real-update-diff-omitted",
      { diff: "", diffOmitted: true, op: "update", snapshotsPruned: true, path: "noop-target.ts" },
      2,
    ],
    [
      "real-update-diff-omitted-no-op",
      { diff: "", diffOmitted: true, path: "noop-target.ts" },
      2,
    ],
    [
      "real-update-different-snapshots",
      { diff: "", op: "update", oldText: "before\n", newText: "before", path: "noop-target.ts" },
      2,
    ],
    ["real-update", { diff: "-before\n+after", op: "update", firstChangedLine: 1, path: "noop-target.ts" }, 2],
  ]) {
    await handlers.get("tool_call")(
      { toolName: "edit", toolCallId: id, input: "[noop-target.ts#ABCD]\nPUT 1.=1:\n+after" },
      ctx,
    )
    await handlers.get("tool_result")(
      { toolName: "edit", toolCallId: id, isError: false, content: [], details },
      ctx,
    )
    assert.equal(spawnedPayloads.length, expectedCount, id)
    spawnedPayloads.length = 0
  }

  // Partial multi-file no-op excludes only the no-op file from after_edit.
  const noopA = join(cwd, "noop-mixed-a.ts")
  const noopB = join(cwd, "noop-mixed-b.ts")
  writeFileSync(noopA, "a\n")
  writeFileSync(noopB, "b\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "noop-mixed",
      input: "[noop-mixed-a.ts#ABCD]\nPUT 1.=1:\n+a2\n[noop-mixed-b.ts#1234]\nPUT 1.=1:\n+b",
    },
    ctx,
  )
  await handlers.get("tool_result")(
    {
      toolName: "edit",
      toolCallId: "noop-mixed",
      isError: false,
      content: [],
      details: {
        diff: "-a\n+a2",
        perFileResults: [
          { diff: "-a\n+a2", op: "update", path: "noop-mixed-a.ts" },
          { diff: "", op: undefined, path: "noop-mixed-b.ts" },
        ],
      },
    },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("noop-mixed-a.ts"), rp("noop-mixed-b.ts")])
  assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("noop-mixed-a.ts")])
  spawnedPayloads.length = 0

  // OMP extension parameter rewrites:
  // - edit rewritten from a -> b skips after_edit for both (a untouched, b had no before_edit)
  // - edit rewritten from a -> MV b to a skips after_edit fail-closed (via details.move or final input)
  // - replace-mode edit rewritten from a -> b also skips after_edit
  const rewriteA = join(cwd, "rewrite-a.ts")
  const rewriteB = join(cwd, "rewrite-b.ts")
  writeFileSync(rewriteA, "a\n")
  writeFileSync(rewriteB, "b\n")
  for (const [id, beforeInput, afterInput, details] of [
    [
      "rewrite-hashline-a-to-b",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      "[rewrite-b.ts#1234]\nPUT 1.=1:\n+b2",
      { path: "rewrite-b.ts", op: "update", diff: "-b\n+b2" },
    ],
    [
      "rewrite-hashline-a-to-b-empty-details",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      "[rewrite-b.ts#1234]\nPUT 1.=1:\n+b2",
      {},
    ],
    [
      "rewrite-hashline-a-to-b-stale-details",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      "[rewrite-b.ts#1234]\nPUT 1.=1:\n+b2",
      { path: "rewrite-a.ts", op: "update", diff: "-a\n+a2" },
    ],
    [
      "rewrite-hashline-to-unrecognized-input",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      "[rewrite-b.ts]\nPUT 1.=1:\n+b2",
      { path: "rewrite-a.ts", op: "update", diff: "-a\n+a2" },
    ],
    [
      "rewrite-hashline-a-to-move-details-only",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      undefined,
      { path: "rewrite-a.ts", move: "rewrite-a.ts", sourcePath: "rewrite-b.ts", op: "update", diff: "-a\n+b" },
    ],
    [
      "rewrite-hashline-a-to-move-empty-details",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      "[rewrite-b.ts#1234]\nMV rewrite-a.ts",
      {},
    ],
    [
      "rewrite-empty-per-file-results",
      "[rewrite-a.ts#ABCD]\nPUT 1.=1:\n+a2",
      undefined,
      { perFileResults: [] },
    ],
    [
      "rewrite-replace-a-to-b",
      { path: "rewrite-a.ts", old_string: "a", new_string: "a2" },
      { path: "rewrite-b.ts", old_string: "b", new_string: "b2" },
      { path: "rewrite-b.ts", op: "update", diff: "-b\n+b2" },
    ],
  ]) {
    await handlers.get("tool_call")({ toolName: "edit", toolCallId: id, input: beforeInput }, ctx)
    assert.equal(spawnedPayloads.length, 1, `${id}: expected before_edit`)
    await handlers.get("tool_result")(
      { toolName: "edit", toolCallId: id, input: afterInput, isError: false, content: [], details },
      ctx,
    )
    assert.equal(spawnedPayloads.length, 1, `${id}: rewritten target or move must suppress after_edit`)
    spawnedPayloads.length = 0
  }
}

// 5. Privacy contract: prose `input` on direct edit is not parsed or serialized.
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
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("target.txt")])
for (const { raw, payload } of spawnedPayloads) {
  assert.equal("dirty_files" in payload, false)
  assert.equal("tool_input" in payload, false)
  assert.equal("tool_result" in payload, false)
  assert.equal(raw.includes("SENTINEL_"), false)
}
spawnedPayloads.length = 0

// 6. Worktree isolation, symlink safety, rename leaf handling, and post-edit re-validation.
const outsideFile = join(outsideDir, "outside.txt")
const otherRepoFile = join(otherRepoDir, "other.txt")
writeFileSync(outsideFile, "outside\n")
writeFileSync(join(cwd, "inside.txt"), "inside\n")
writeFileSync(otherRepoFile, "other\n")
const extraEscapeLines = []
if (process.platform !== "win32") {
  symlinkSync(outsideFile, join(cwd, "escape-link.txt"))
  extraEscapeLines.push("[escape-link.txt#1111]", "PUT >1:", "+escape")
}
await handlers.get("tool_call")(
  {
    toolName: "edit",
    toolCallId: "multi-repo-isolation",
    input: [
      `[${outsideFile}#AAAA]`,
      "PUT >1:",
      "+outside",
      "[.git/HEAD#BBBB]",
      "PUT >1:",
      "+git-internal",
      ...extraEscapeLines,
      "[inside.txt#CCCC]",
      "PUT >1:",
      "+inside",
      `[${otherRepoFile}#DDDD]`,
      "PUT >1:",
      "+other",
    ].join("\n"),
  },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "multi-repo-isolation", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 4)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("inside.txt")])
assert.deepEqual(spawnedPayloads[1].payload.will_edit_filepaths, [resolve(realOtherRepoDir, "other.txt")])
spawnedPayloads.length = 0

// Checked-out Git submodule inside the superproject is tracked normally (not rejected as cross-worktree).
const submodDir = join(cwd, "submod")
mkdirSync(submodDir, { recursive: true })
writeFileSync(join(submodDir, ".git"), "gitdir: ../.git/modules/submod\n")
writeFileSync(join(submodDir, "sub.ts"), "sub\n")
await handlers.get("tool_call")(
  { toolName: "edit", toolCallId: "submodule-hashline-edit", input: "[submod/sub.ts#ABCD]\nPUT 1.=1:\n+sub2" },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "submodule-hashline-edit", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("submod/sub.ts")])
assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("submod/sub.ts")])
spawnedPayloads.length = 0

if (process.platform !== "win32") {
  // In-repo symlink staying inside superproject targeting a folder containing a submodule still works.
  const nestedSubParent = join(cwd, "nested-sub-parent")
  const nestedSub = join(nestedSubParent, "sub")
  mkdirSync(nestedSub, { recursive: true })
  writeFileSync(join(nestedSub, ".git"), "gitdir: ../../.git/modules/sub\n")
  writeFileSync(join(nestedSub, "nested.ts"), "nested\n")
  symlinkSync("nested-sub-parent", join(cwd, "nested-sub-alias"))
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "symlink-to-submodule-parent", input: "[nested-sub-alias/sub/nested.ts#ABCD]\nPUT 1.=1:\n+nested2" },
    ctx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "symlink-to-submodule-parent", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("nested-sub-parent/sub/nested.ts")])
  spawnedPayloads.length = 0

  // Standalone worktree whose `.git` is a symlink to a valid Git directory is recognized.
  const externalGitDir = join(outsideDir, "symlinked-git-dir")
  mkdirSync(externalGitDir, { recursive: true })
  writeFileSync(join(externalGitDir, "HEAD"), "ref: refs/heads/main\n")
  const symlinkGitRepo = join(isolatedRoot, "symlink-git-repo")
  mkdirSync(symlinkGitRepo, { recursive: true })
  symlinkSync(externalGitDir, join(symlinkGitRepo, ".git"))
  const symlinkGitFile = join(symlinkGitRepo, "tracked.ts")
  writeFileSync(symlinkGitFile, "ok\n")
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "symlink-dot-git", input: `[${symlinkGitFile}#ABCD]\nPUT 1.=1:\n+ok2` },
    ctx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "symlink-dot-git", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [realpathSync.native(symlinkGitFile)])
  spawnedPayloads.length = 0

  // Lexical `.git` path inside a repo whose `.git` symlinks to an in-repo dir is still rejected.
  const inRepoMetaRepo = join(isolatedRoot, "in-repo-git-meta")
  mkdirSync(join(inRepoMetaRepo, "metadata"), { recursive: true })
  writeFileSync(join(inRepoMetaRepo, "metadata", "HEAD"), "ref: refs/heads/main\n")
  writeFileSync(join(inRepoMetaRepo, "metadata", "config"), "[core]\n")
  symlinkSync("metadata", join(inRepoMetaRepo, ".git"))
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "lexical-dot-git-symlink", input: `[${join(inRepoMetaRepo, ".git", "config")}#ABCD]\nPUT 1.=1:\n+x` },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 0, "lexical .git/config must not be checkpointed even when .git symlinks in-repo")
}

if (process.platform !== "win32") {
  // Symlinked session cwd works for write; cross-repo dir/file symlinks and symlink swaps are blocked.
  const pkgDir = join(cwd, "packages", "pkg")
  mkdirSync(pkgDir, { recursive: true })
  const symlinkedCwd = join(outsideDir, "pkg-link")
  symlinkSync(pkgDir, symlinkedCwd)
  const symlinkCtx = { ...ctx, cwd: symlinkedCwd }
  await handlers.get("tool_call")(
    { toolName: "write", toolCallId: "symlinked-cwd-write", input: { path: "new.txt" } },
    symlinkCtx,
  )
  await handlers.get("tool_result")(
    { toolName: "write", toolCallId: "symlinked-cwd-write", isError: false, content: [], details: {} },
    symlinkCtx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("packages/pkg/new.txt")])
  spawnedPayloads.length = 0

  symlinkSync(otherRepoDir, join(cwd, "vendor-other-repo"))
  symlinkSync(otherRepoDir, join(pkgDir, "vendor-other-repo"))
  const chainedTargetLink = join(outsideDir, "direct-to-vendor-link")
  symlinkSync(join(pkgDir, "vendor-other-repo"), chainedTargetLink)
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "dir-symlink-to-other-repo", input: { path: "vendor-other-repo/other.txt" } },
    ctx,
  )
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "symlink-cwd-to-other-repo", input: { path: "vendor-other-repo/other.txt" } },
    symlinkCtx,
  )
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "chained-outside-symlink-to-other-repo",
      input: { path: join(chainedTargetLink, "other.txt") },
    },
    ctx,
  )
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "dir-entry-ignored", input: { path: "packages" } },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 0)

  // Rename preserves in-repo symlink leaf and blocks cross-repo/outside symlink leaf.
  writeFileSync(join(cwd, "rename-src.txt"), "src\n")
  writeFileSync(join(cwd, "rename-target.txt"), "target\n")
  symlinkSync("rename-target.txt", join(cwd, "rename-dst-link.txt"))
  await handlers.get("tool_call")(
    { toolName: "custom_rename", toolCallId: "rename-symlink-leaf", input: { from: "rename-src.txt", to: "rename-dst-link.txt" } },
    ctx,
  )
  await handlers.get("tool_result")(
    { toolName: "custom_rename", toolCallId: "rename-symlink-leaf", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("rename-src.txt"), rp("rename-dst-link.txt")])
  spawnedPayloads.length = 0

  const outsideLinkToOther = join(outsideDir, "outside-link-to-other.txt")
  symlinkSync(otherRepoFile, outsideLinkToOther)
  await handlers.get("tool_call")(
    { toolName: "custom_rename", toolCallId: "rename-outside-link", input: { from: outsideLinkToOther, to: join(outsideDir, "moved.txt") } },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 0)

  // Swapping an accepted file to a symlink targeting a sibling before tool_result suppresses after_edit.
  const swappedTarget = join(cwd, "swapped-before.txt")
  const dirtySibling = join(cwd, "dirty-sibling.txt")
  writeFileSync(swappedTarget, "before\n")
  writeFileSync(dirtySibling, "human\n")
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "swap-to-sibling", input: { path: "swapped-before.txt" } },
    ctx,
  )
  unlinkSync(swappedTarget)
  symlinkSync(dirtySibling, swappedTarget)
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "swap-to-sibling", isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 1, "after_edit must not retarget a swapped symlink")
  spawnedPayloads.length = 0
}

// 7. Per-repo 1,000-file cap, 8-worktree cap, and deeply nested write path.
for (let i = 0; i < 1005; i += 1) {
  writeFileSync(join(cwd, `cap-${i}.txt`), "x\n")
}
await handlers.get("tool_call")(
  {
    toolName: "edit",
    toolCallId: "cap-1000-files",
    input: Array.from({ length: 1005 }, (_, i) => `[cap-${i}.txt#1234]\nPUT >1:\n+x`).join("\n"),
  },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "cap-1000-files", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 2)
assert.equal(spawnedPayloads[0].payload.will_edit_filepaths.length, 1000)
assert.equal(spawnedPayloads[1].payload.edited_filepaths.length, 1000)
spawnedPayloads.length = 0

const extraRepoPatchLines = []
for (let i = 0; i < 10; i += 1) {
  const r = join(isolatedRoot, `extra-repo-${i}`)
  mkdirSync(join(r, ".git"), { recursive: true })
  writeFileSync(join(r, ".git", "HEAD"), "ref: refs/heads/main\n")
  writeFileSync(join(r, "f.txt"), "f\n")
  extraRepoPatchLines.push(`[${join(r, "f.txt")}#1234]`, "PUT >1:", "+ok")
}
const extraRepo0Second = join(isolatedRoot, "extra-repo-0", "f2.txt")
writeFileSync(extraRepo0Second, "f2\n")
extraRepoPatchLines.push(`[${extraRepo0Second}#5678]`, "PUT >1:", "+ok2")
await handlers.get("tool_call")(
  { toolName: "edit", toolCallId: "worktree-cap", input: extraRepoPatchLines.join("\n") },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "worktree-cap", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 16)
assert.equal(spawnedPayloads[0].payload.will_edit_filepaths.length, 2, "later files for an already-accepted worktree must not be dropped at the 8-worktree cap")
spawnedPayloads.length = 0

const deepMissing = join(...Array.from({ length: 20 }, (_, i) => `missing-${i}`), "leaf.txt")
await handlers.get("tool_call")(
  { toolName: "write", toolCallId: "deep-missing-path", input: { path: deepMissing } },
  ctx,
)
await handlers.get("tool_result")(
  { toolName: "write", toolCallId: "deep-missing-path", isError: false, content: [], details: {} },
  ctx,
)
assert.equal(spawnedPayloads.length, 2)
assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp(deepMissing)])
spawnedPayloads.length = 0

// 8. Pre-edit failure gating: non-zero exit and exit-0 stderr failure suppress after_edit,
//    while benign [perf] stderr lines do not false-trigger.
for (const [id, code, stderrText, expectedCount] of [
  ["before-nonzero", 1, "", 1],
  [
    "before-stderr-failed",
    0,
    "[perf] build_checkpoint_files: read_file=0.1ms\n".repeat(120)
      + "Failed to send checkpoint to background worker: daemon rejected checkpoint\n",
    1,
  ],
  ["before-perf-benign", 0, "[perf] build_checkpoint_files: path=foo preset error: bar.txt\n", 2],
]) {
  mockExitCode = code
  mockStderr = stderrText
  await handlers.get("tool_call")({ toolName: "edit", toolCallId: id, input: { path: `${id}.txt` } }, ctx)
  mockExitCode = 0
  mockStderr = ""
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: id, isError: false, content: [], details: {} },
    ctx,
  )
  assert.equal(spawnedPayloads.length, expectedCount, id)
  spawnedPayloads.length = 0
}

// 9. Switching ctx.model between tool_call and tool_result preserves the initiating model
//    for both edit (`after_edit`) and bash (`after_command`).
{
  const switchFile = join(cwd, "model-switch.txt")
  writeFileSync(switchFile, "before\n")
  const switchingCtx = {
    cwd,
    model: { id: "model-a" },
    sessionManager: ctx.sessionManager,
  }
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "edit-model-switch", input: { path: "model-switch.txt" } },
    switchingCtx,
  )
  switchingCtx.model = { id: "model-b" }
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "edit-model-switch", isError: false, content: [], details: {} },
    switchingCtx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.equal(spawnedPayloads[0].payload.model, "model-a")
  assert.equal(spawnedPayloads[1].payload.model, "model-a")
  spawnedPayloads.length = 0

  const overridePath = join(homedir(), ".pi", "agent", "git-ai.override.json")
  const originalOverride = readFileSync(overridePath, "utf8")
  try {
    const parsedOverride = JSON.parse(originalOverride)
    delete parsedOverride.tools.bash
    writeFileSync(overridePath, JSON.stringify(parsedOverride))
    const bashHandlers = new Map()
    extension({ on(name, handler) { bashHandlers.set(name, handler) } })

    switchingCtx.model = { id: "model-a" }
    await bashHandlers.get("tool_call")(
      { toolName: "bash", toolCallId: "bash-model-switch", input: { command: "echo hi" } },
      switchingCtx,
    )
    switchingCtx.model = { id: "model-b" }
    await bashHandlers.get("tool_result")(
      { toolName: "bash", toolCallId: "bash-model-switch", isError: false, content: [], details: {} },
      switchingCtx,
    )
    assert.equal(spawnedPayloads.length, 2)
    assert.equal(spawnedPayloads[0].payload.hook_event_name, "before_command")
    assert.equal(spawnedPayloads[0].payload.model, "model-a")
    assert.equal(spawnedPayloads[1].payload.hook_event_name, "after_command")
    assert.equal(spawnedPayloads[1].payload.model, "model-a")
    spawnedPayloads.length = 0
  } finally {
    writeFileSync(overridePath, originalOverride)
  }
}

// 10. Confirmed `op: "delete"` entry recreated on disk before `tool_result` is skipped
//     so externally recreated human content is not attributed to Pi, while sibling updates remain tracked.
{
  const deletedRecreated = join(cwd, "deleted-recreated.txt")
  const siblingUpdated = join(cwd, "sibling-updated.txt")
  writeFileSync(deletedRecreated, "original\n")
  writeFileSync(siblingUpdated, "before\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "delete-recreated-multi",
      input: "[deleted-recreated.txt#1111]\nREM\n[sibling-updated.txt#2222]\nPUT 1.=1:\n+after",
    },
    ctx,
  )
  unlinkSync(deletedRecreated)
  writeFileSync(deletedRecreated, "recreated by human\n")
  writeFileSync(siblingUpdated, "after\n")
  await handlers.get("tool_result")(
    {
      toolName: "edit",
      toolCallId: "delete-recreated-multi",
      isError: false,
      content: [],
      details: {
        perFileResults: [
          { path: "deleted-recreated.txt", op: "delete", diff: "-original\n" },
          { path: "sibling-updated.txt", op: "update", diff: "-before\n+after\n" },
        ],
      },
    },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[0].payload.will_edit_filepaths, [rp("deleted-recreated.txt"), rp("sibling-updated.txt")])
  assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [rp("sibling-updated.txt")])
  spawnedPayloads.length = 0

  // Single-file delete recreated before tool_result suppresses after_edit entirely.
  const singleDeletedRecreated = join(cwd, "single-deleted-recreated.txt")
  writeFileSync(singleDeletedRecreated, "original\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "delete-recreated-single",
      input: { path: "single-deleted-recreated.txt", input: "[single-deleted-recreated.txt#1111]\nREM" },
    },
    ctx,
  )
  unlinkSync(singleDeletedRecreated)
  writeFileSync(singleDeletedRecreated, "recreated by human\n")
  await handlers.get("tool_result")(
    {
      toolName: "edit",
      toolCallId: "delete-recreated-single",
      isError: false,
      content: [],
      details: { path: "single-deleted-recreated.txt", op: "delete", diff: "-original\n" },
    },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 1, "recreated single-file delete must suppress after_edit")
  spawnedPayloads.length = 0
}

// 11. Resumed pending tool call resolves initiating assistant message model by `toolCallId`
//     even when `ctx.model` was switched before `tool_call`; fresh unseen toolCallIds use `ctx.model`.
{
  const resumedSessionPath = join(isolatedRoot, "resumed-session.jsonl")
  const baseSession = readFileSync(sessionPath, "utf8").trimEnd()
  const assistantTurnA = JSON.stringify({
    type: "message",
    id: "aaaa9999",
    parentId: "22222222",
    timestamp: "2026-03-31T10:05:00.000Z",
    message: {
      role: "assistant",
      provider: "anthropic",
      model: "model-a",
      content: [
        { type: "toolCall", id: "resumed-tc-1", name: "edit", arguments: { path: "resumed.txt" } },
      ],
      timestamp: 1774951500000,
    },
  })
  writeFileSync(resumedSessionPath, `${baseSession}\n${assistantTurnA}\n`)
  writeFileSync(join(cwd, "resumed.txt"), "before\n")

  const resumedCtx = {
    cwd,
    model: { id: "model-b" },
    sessionManager: {
      getSessionFile: () => resumedSessionPath,
      getSessionId: () => "pi-session-123",
    },
  }

  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "resumed-tc-1", input: { path: "resumed.txt" } },
    resumedCtx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "resumed-tc-1", isError: false, content: [], details: {} },
    resumedCtx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.equal(spawnedPayloads[0].payload.model, "model-a")
  assert.equal(spawnedPayloads[1].payload.model, "model-a")
  spawnedPayloads.length = 0

  // A brand-new toolCallId not yet recorded in session history still uses active ctx.model (`model-b`).
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "fresh-tc-2", input: { path: "resumed.txt" } },
    resumedCtx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "fresh-tc-2", isError: false, content: [], details: {} },
    resumedCtx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.equal(spawnedPayloads[0].payload.model, "model-b")
  assert.equal(spawnedPayloads[1].payload.model, "model-b")
  spawnedPayloads.length = 0

  // When sessionManager exposes in-memory getBranch(), resumed calls match from memory and
  // fresh calls use ctx.model without re-scanning session JSONL on disk.
  const branchCtx = {
    cwd,
    model: { id: "model-c" },
    sessionManager: {
      getSessionFile: () => join(isolatedRoot, "nonexistent-session.jsonl"),
      getSessionId: () => "pi-session-123",
      getBranch: () => [JSON.parse(assistantTurnA)],
    },
  }
  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "resumed-tc-1", input: { path: "resumed.txt" } },
    branchCtx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "resumed-tc-1", isError: false, content: [], details: {} },
    branchCtx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.equal(spawnedPayloads[0].payload.model, "model-a")
  assert.equal(spawnedPayloads[1].payload.model, "model-a")
  spawnedPayloads.length = 0

  await handlers.get("tool_call")(
    { toolName: "edit", toolCallId: "fresh-branch-tc", input: { path: "resumed.txt" } },
    branchCtx,
  )
  await handlers.get("tool_result")(
    { toolName: "edit", toolCallId: "fresh-branch-tc", isError: false, content: [], details: {} },
    branchCtx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.equal(spawnedPayloads[0].payload.model, "model-c")
  assert.equal(spawnedPayloads[1].payload.model, "model-c")
  spawnedPayloads.length = 0
}

// 12. Cross-worktree delete recreated between worktree A and worktree B's `after_edit` is skipped,
//     and genuinely absent `op: "delete"` entries pass explicit empty `dirty_files` overrides.
{
  const wtAFile = join(cwd, "wt-a-update.txt")
  const wtBDeleted = join(otherRepoDir, "wt-b-deleted.txt")
  writeFileSync(wtAFile, "before\n")
  writeFileSync(wtBDeleted, "to delete\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "cross-wt-delete-between-checkpoints",
      input: `[wt-a-update.txt#1111]\nPUT 1.=1:\n+after\n[${wtBDeleted}#2222]\nREM`,
    },
    ctx,
  )
  writeFileSync(wtAFile, "after\n")
  unlinkSync(wtBDeleted)

  // Recreate worktree B's deleted file while worktree A's `after_edit` is executing.
  onSpawnPayload = (payload) => {
    if (payload.hook_event_name === "after_edit" && payload.edited_filepaths?.includes(rp("wt-a-update.txt"))) {
      writeFileSync(wtBDeleted, "recreated outside Pi\n")
    }
  }
  try {
    await handlers.get("tool_result")(
      {
        toolName: "edit",
        toolCallId: "cross-wt-delete-between-checkpoints",
        isError: false,
        content: [],
        details: {
          perFileResults: [
            { path: "wt-a-update.txt", op: "update", diff: "-before\n+after\n" },
            { path: wtBDeleted, op: "delete", diff: "-to delete\n" },
          ],
        },
      },
      ctx,
    )
  } finally {
    onSpawnPayload = null
  }
  // 2 before_edit (repo A + repo B) + 1 after_edit (repo A only; repo B skipped after recreation).
  assert.equal(spawnedPayloads.length, 3)
  assert.equal(spawnedPayloads[2].payload.hook_event_name, "after_edit")
  assert.deepEqual(spawnedPayloads[2].payload.edited_filepaths, [rp("wt-a-update.txt")])
  assert.equal("dirty_files" in spawnedPayloads[2].payload, false)
  spawnedPayloads.length = 0

  // When an `op: "delete"` file stays absent, `after_edit` passes `dirty_files[path] = ""`
  // only for the deleted path (leaving normal updates without `dirty_files`).
  const stillDeleted = join(cwd, "confirmed-absent-delete.txt")
  const siblingKeep = join(cwd, "confirmed-sibling-update.txt")
  writeFileSync(stillDeleted, "gone\n")
  writeFileSync(siblingKeep, "old\n")
  await handlers.get("tool_call")(
    {
      toolName: "edit",
      toolCallId: "confirmed-delete-dirty-override",
      input: "[confirmed-absent-delete.txt#1111]\nREM\n[confirmed-sibling-update.txt#2222]\nPUT 1.=1:\n+new",
    },
    ctx,
  )
  unlinkSync(stillDeleted)
  writeFileSync(siblingKeep, "new\n")
  await handlers.get("tool_result")(
    {
      toolName: "edit",
      toolCallId: "confirmed-delete-dirty-override",
      isError: false,
      content: [],
      details: {
        perFileResults: [
          { path: "confirmed-absent-delete.txt", op: "delete", diff: "-gone\n" },
          { path: "confirmed-sibling-update.txt", op: "update", diff: "-old\n+new\n" },
        ],
      },
    },
    ctx,
  )
  assert.equal(spawnedPayloads.length, 2)
  assert.deepEqual(spawnedPayloads[1].payload.edited_filepaths, [
    rp("confirmed-absent-delete.txt"),
    rp("confirmed-sibling-update.txt"),
  ])
  assert.deepEqual(spawnedPayloads[1].payload.dirty_files, {
    [rp("confirmed-absent-delete.txt")]: "",
  })
  spawnedPayloads.length = 0
}

// 13. Absolute FIFO path with trailing slash (and ENOTDIR paths under existing non-directories)
//     must not be accepted as missing write targets (would block checkpoint reader on idle pipe).
if (process.platform !== "win32") {
  const fifoPath = join(cwd, "events.pipe")
  const mkfifo = childProcess.spawnSync("mkfifo", [fifoPath])
  assert.equal(mkfifo.status, 0, "mkfifo should create test named pipe")
  const regularNotDir = join(cwd, "regular-not-dir.txt")
  writeFileSync(regularNotDir, "file\n")

  for (const [id, targetPath] of [
    ["write-fifo-trailing-slash", `${fifoPath}/`],
    ["write-fifo-direct", fifoPath],
    ["write-under-regular-file", `${regularNotDir}/child.txt`],
  ]) {
    await handlers.get("tool_call")({ toolName: "write", toolCallId: id, input: { path: targetPath } }, ctx)
    await handlers.get("tool_result")(
      { toolName: "write", toolCallId: id, isError: false, content: [], details: {} },
      ctx,
    )
    assert.equal(spawnedPayloads.length, 0, id)
  }
}
