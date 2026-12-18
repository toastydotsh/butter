import { Plugin } from "@opencode/plugin"
import { spawnSync } from "node:child_process"

function record(directory: string, payload: Record<string, unknown>) {
  spawnSync("butter", ["hook", "event"], {
    cwd: directory,
    input: JSON.stringify({ harness: "opencode", cwd: directory, ...payload }),
    stdio: ["pipe", "ignore", "ignore"],
    timeout: 10_000,
  })
}

export default Plugin.define({
  id: "butter",
  async setup(ctx) {
    const directory = ctx.location.directory
    await ctx.session.hook("prompt", (event: any) => {
      record(directory, { event: "prompt", text: event.prompt?.text, session: event.sessionID })
    })
    await ctx.tool.hook("execute.after", (event: any) => {
      record(directory, { event: "tool", tool: event.tool, input: event.input, session: event.sessionID })
    })
  },
})
