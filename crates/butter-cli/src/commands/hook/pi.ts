import type { ExtensionAPI } from "@earendil-works/pi-coding-agent"
import { spawnSync } from "node:child_process"

function record(payload: Record<string, unknown>) {
  const cwd = process.cwd()
  spawnSync("butter", ["hook", "event"], {
    cwd,
    input: JSON.stringify({ harness: "pi", cwd, ...payload }),
    stdio: ["pipe", "ignore", "ignore"],
    timeout: 10_000,
  })
}

export default function (pi: ExtensionAPI) {
  const inputs = new Map<string, unknown>()

  pi.on("input", async (event: any) => {
    record({ event: "prompt", text: event.text })
  })
  pi.on("tool_execution_start", async (event: any) => {
    inputs.set(event.toolCallId, event.args)
  })
  pi.on("tool_execution_end", async (event: any) => {
    record({ event: "tool", tool: event.toolName, input: inputs.get(event.toolCallId) })
    inputs.delete(event.toolCallId)
  })
  pi.on("agent_end", async (event: any) => {
    const reply = [...(event.messages ?? [])].reverse().find((message: any) => message.role === "assistant")
    const text = (reply?.content ?? [])
      .filter((part: any) => part.type === "text")
      .map((part: any) => part.text)
      .join("\n")
    if (text) record({ event: "reply", text })
  })
}
