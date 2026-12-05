import { Agent, run } from "@openai/agents";
import { Kumoba } from "kumoba";
import { createTools } from "./tools.ts";

const kumoba = Kumoba.fromEnv();
const sandbox = await kumoba.create({
  image: "default",
  user: "kumoba",
  network: "blocked",
  labels: { example: "openai-agents" },
});

try {
  const agent = new Agent({
    name: "Coder",
    instructions:
      "You can run code in an isolated Linux VM with the run_code, write_file and read_file tools.",
    tools: createTools(sandbox),
  });
  const result = await run(
    agent,
    "Write a Python script to /workspace/primes.py that prints the first 20 prime numbers, run it, and tell me the output."
  );
  console.log(result.finalOutput);
} finally {
  await sandbox.delete();
}
