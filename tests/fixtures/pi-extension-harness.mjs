import { execFile } from "node:child_process"
import { readFile, rename, rm, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { pathToFileURL } from "node:url"
import { promisify } from "node:util"

const [extensionPath, repository, sessionPath, shape, gitAiBinary] = process.argv.slice(2)
const exec = promisify(execFile)
const { default: extension } = await import(pathToFileURL(extensionPath).href)
const handlers = new Map()
extension({ on(name, handler) { handlers.set(name, handler) } })
const context = {
  cwd: repository,
  sessionManager: { getSessionFile: () => sessionPath },
}

async function edit(id, input, mutate) {
  const event = { toolName: "edit", toolCallId: id, input }
  await handlers.get("tool_call")(event, context)
  await mutate()
  await handlers.get("tool_result")({ ...event, isError: false, content: [], details: {} }, context)
}

await edit("legacy-edit", { path: "legacy.txt" }, () =>
  writeFile(join(repository, "legacy.txt"), "// baseline\n// legacy AI\n"))

// These manual edits must remain outside the AI attribution, even though the
// first two files are subsequently touched by the same multi-file tool call.
await writeFile(join(repository, "first.txt"), "// baseline\n// manual first\n")
await writeFile(join(repository, "second.txt"), "// baseline\n// manual second\n")
await exec(gitAiBinary, ["checkpoint", "mock_known_human", join(repository, "first.txt"), join(repository, "second.txt")], { cwd: repository })
const patch = [
  "*** Begin Patch",
  "[first.txt#ABCD]",
  "PUT >2:",
  "+// AI first",
  "+[unrelated.txt#CAFE]",
  "+MV unrelated.txt",
  "[second.txt#1234]",
  "PUT >2:",
  "+// AI second",
  "[move source.txt#5678]",
  "PUT 1.=1:",
  "+// AI moved",
  'MV "renamed file.txt"',
  "[removed.txt#9ABC]",
  "REM",
  "[first.txt#ABCD]",
  "PUT 1.=1:",
  "+// baseline",
  "*** End Patch",
].join("\r\n")

await edit("hashline-edit", shape === "raw" ? patch : { input: patch }, async () => {
  await writeFile(join(repository, "first.txt"), "// baseline\n// manual first\n// AI first\n[unrelated.txt#CAFE]\nMV unrelated.txt\n")
  await writeFile(join(repository, "second.txt"), "// baseline\n// manual second\n// AI second\n")
  await rename(join(repository, "move source.txt"), join(repository, "renamed file.txt"))
  await writeFile(join(repository, "renamed file.txt"), "// AI moved\n")
  await rm(join(repository, "removed.txt"))
  // A patch-body line that resembles a header or MV operation must not cause
  // an unrelated concurrent edit to be claimed as AI-authored.
  await writeFile(join(repository, "unrelated.txt"), "// baseline\n// unrelated manual\n")
})

// An unmatched duplicate result must not claim a later manual edit.
await writeFile(join(repository, "first.txt"), (await readFile(join(repository, "first.txt"), "utf8")) + "// manual after\n")
await handlers.get("tool_result")({ toolName: "edit", toolCallId: "hashline-edit", isError: false, content: [], details: {} }, context)
await exec(gitAiBinary, ["checkpoint", "mock_known_human", join(repository, "first.txt"), join(repository, "unrelated.txt")], { cwd: repository })
