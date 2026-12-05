import { query } from "@anthropic-ai/claude-agent-sdk";
import { Kumoba } from "kumoba";
import { createKumobaServer } from "./tools.ts";

const kumoba = Kumoba.fromEnv();
const sandbox = await kumoba.create({
  image: "default",
  user: "kumoba",
  network: "blocked",
  labels: { example: "claude-agent-sdk" },
});

try {
  for await (const message of query({
    prompt:
      "Write a Python script to /workspace/primes.py that prints the first 20 prime numbers, run it, and tell me the output.",
    options: {
      systemPrompt: "You can run code in an isolated Linux VM with the kumoba tools.",
      mcpServers: { kumoba: createKumobaServer(sandbox) },
      tools: [],
      allowedTools: [
        "mcp__kumoba__run_code",
        "mcp__kumoba__write_file",
        "mcp__kumoba__read_file",
        "mcp__kumoba__screenshot",
      ],
    },
  })) {
    if (message.type === "result" && message.subtype === "success") console.log(message.result);
  }
} finally {
  await sandbox.delete();
}
