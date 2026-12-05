import { readFile, rename, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [extensionPath, repository, sessionPath, outsidePath, otherRepository] = process.argv.slice(2)
const { default: extension } = await import(pathToFileURL(extensionPath).href)
const handlers = new Map()
extension({ on(name, handler) { handlers.set(name, handler) } })

const sessionHeader = (await readFile(sessionPath, "utf8"))
  .split("\n")
  .filter(Boolean)
  .map(JSON.parse)
  .find((entry) => entry.type === "session")

const context = {
  cwd: repository,
  model: { id: "fixture-model" },
  sessionManager: {
    getSessionFile: () => sessionPath,
    getSessionId: () => sessionHeader.id,
  },
}

async function edit(id, input, mutate) {
  const event = { toolName: "edit", toolCallId: id, input }
  await handlers.get("tool_call")(event, context)
  await mutate()
  await handlers.get("tool_result")({ ...event, isError: false, content: [], details: {} }, context)
}

await edit("legacy-edit", { path: "legacy.txt" }, () =>
  writeFile(join(repository, "legacy.txt"), "// baseline\n// legacy AI\n"))

await edit("raw-edit", "[raw.txt#abcd]\nPUT >1:\n+// raw AI", () =>
  writeFile(join(repository, "raw.txt"), "// baseline\n// raw AI\n"))

await edit(
  "underscore-input-edit",
  {
    _input: "[underscore-a.txt#1234]\nPUT >1:\n+// AI under a\n[underscore-b.txt#5678]\nPUT >1:\n+// AI under b",
    paths: ["underscore-a.txt", "underscore-b.txt"],
  },
  async () => {
    await writeFile(join(repository, "underscore-a.txt"), "// baseline\n// AI under a\n")
    await writeFile(join(repository, "underscore-b.txt"), "// baseline\n// AI under b\n")
  },
)

// Whole-file MV patches are withheld fail-closed so moved human lines are never attributed to Pi.
await edit(
  "mv-patches-fail-closed",
  {
    input: [
      '["move source.txt" #5678 ]',
      'MV "renamed file.txt"',
      "[overwrite dst.txt#1234]",
      "PUT >1:",
      "+// discarded dst edit",
      "[overwrite src.txt#5678]",
      'MV "overwrite dst.txt"',
      "[./ lead-space dst.txt#1234]",
      "PUT >1:",
      "+// discarded lead-space dst edit",
      "[lead-space src.txt#5678]",
      'MV " lead-space dst.txt"',
      "[localhost/dst.txt#1234]",
      "PUT >1:",
      "+// discarded localhost dst edit",
      "[localhost-src.txt#5678]",
      "MV file://localhost/dst.txt",
    ].join("\n"),
  },
  async () => {
    await rename(join(repository, "move source.txt"), join(repository, "renamed file.txt"))
    await rename(join(repository, "overwrite src.txt"), join(repository, "overwrite dst.txt"))
    await rename(join(repository, "lead-space src.txt"), join(repository, " lead-space dst.txt"))
    await rename(join(repository, "localhost-src.txt"), join(repository, "localhost", "dst.txt"))
  },
)

// Cross-repo CUT + register-backed PUT skips the paste destination so moved human lines stay unattributed.
await edit(
  "cross-repo-register-paste",
  {
    input: [
      "[cut-src.txt#1234]",
      "CUT 2.=2 @saved",
      `[${join(otherRepository, "paste-dst.txt")}#5678]`,
      "PUT >$ @saved",
    ].join("\n"),
  },
  async () => {
    await writeFile(join(repository, "cut-src.txt"), "// baseline\n")
    await writeFile(join(otherRepository, "paste-dst.txt"), "// baseline\n// manual cut\n")
  },
)

const patch = [
  "\uFEFF[ *** Begin Patch ]",
  "[empty.txt#ABCD]",
  " \t",
  '["first.txt" #abcd ] \t',
  "PUT >2:",
  "+// AI first",
  "+[unrelated.txt#CAFE]",
  "+MV unrelated.txt",
  "  *** End Patch",
  "[config##hostname.home#1a2b]\u0085\t",
  "PUT >1:",
  "+// AI config",
  `[${outsidePath}#abcd]`,
  "PUT >1:",
  "+// outside edit",
  `[${join(otherRepository, "other.txt")}#abcd]`,
  "PUT >1:",
  "+// AI other",
  "[Update File: labeled.txt#1234]",
  "PUT >1:",
  "+// AI labeled",
  "[:./colon-prefix.txt#5678]",
  "PUT >1:",
  "+// AI colon-prefix",
  "[ *** End Patch ]",
  "[ignored.txt#CAFE]",
  "PUT >1:",
  "+// must not be claimed",
].join("\r\n")

await edit("hashline-edit", { input: patch }, async () => {
  await writeFile(
    join(repository, "first.txt"),
    "// baseline\n// manual first\n// AI first\n[unrelated.txt#CAFE]\nMV unrelated.txt\n  *** End Patch\n",
  )
  await writeFile(join(repository, "config##hostname.home"), "// baseline\n// AI config\n")
  await writeFile(outsidePath, "// baseline\n// outside edit\n")
  await writeFile(join(otherRepository, "other.txt"), "// baseline\n// AI other\n")
  await writeFile(join(repository, "labeled.txt"), "// baseline\n// AI labeled\n")
  await writeFile(join(repository, "colon-prefix.txt"), "// baseline\n// AI colon-prefix\n")
  // Concurrent manual edits to empty/body-lookalike/post-End-Patch files must stay human.
  await writeFile(join(repository, "empty.txt"), "// baseline\n// manual empty\n")
  await writeFile(join(repository, "unrelated.txt"), "// baseline\n// manual unrelated\n")
  await writeFile(join(repository, "ignored.txt"), "// baseline\n// manual ignored\n")
})

// An unmatched duplicate result must not claim a later manual edit.
await writeFile(
  join(repository, "first.txt"),
  (await readFile(join(repository, "first.txt"), "utf8")) + "// manual after\n",
)
await handlers.get("tool_result")(
  { toolName: "edit", toolCallId: "hashline-edit", isError: false, content: [], details: {} },
  context,
)
