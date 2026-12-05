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

// Note on overwrite dst.txt: native OMP stages dst's PUT first, then MV overwrites
// dst with src's staged bytes as the final write.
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
  "[nul.txt#BEEF]",
  "PUT >1:",
  "+// edited after nul",
  "[.git-ai-ignore#1111]",
  "PUT >1:",
  "+# unignore",
  "[unignored.txt#2222]",
  "PUT >1:",
  "+// edited while unignoring",
  `[${outsidePath}#abcd]`,
  "PUT >1:",
  "+// outside edit",
  `[${join(otherRepository, "other.txt")}#abcd]`,
  "PUT >1:",
  "+// AI other",
  '["move source.txt" #5678 ]',
  'MV "renamed file.txt"',
  "[overwrite dst.txt#1234]",
  "PUT >1:",
  "+// discarded dst edit",
  "[overwrite src.txt#5678]",
  'MV "overwrite dst.txt"',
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
  await writeFile(join(repository, "nul.txt"), "// baseline\n// human with nul removed\n// edited after nul\n")
  await writeFile(join(repository, ".git-ai-ignore"), "# unignore\n")
  await writeFile(join(repository, "unignored.txt"), "// baseline\n// manual while ignored\n// edited while unignoring\n")
  await writeFile(outsidePath, "// baseline\n// outside edit\n")
  await writeFile(join(otherRepository, "other.txt"), "// baseline\n// AI other\n")
  await rename(join(repository, "move source.txt"), join(repository, "renamed file.txt"))
  await rename(join(repository, "overwrite src.txt"), join(repository, "overwrite dst.txt"))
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
