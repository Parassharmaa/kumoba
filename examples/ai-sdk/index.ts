import { openai } from "@ai-sdk/openai";
import { generateText, isStepCount } from "ai";
import { Kumoba } from "kumoba";
import { createTools } from "./tools.ts";

const kumoba = Kumoba.fromEnv();
const sandbox = await kumoba.create({
  image: "default",
  user: "kumoba",
  network: "blocked",
  labels: { example: "ai-sdk" },
});

try {
  const { text } = await generateText({
    model: openai("gpt-6.2-sol"),
    tools: createTools(sandbox),
    stopWhen: isStepCount(10),
    system:
      "You can run code in an isolated Linux VM with the run_code, write_file and read_file tools.",
    prompt:
      "Write a Python script to /workspace/primes.py that prints the first 20 prime numbers, run it, and tell me the output.",
  });
  console.log(text);
} finally {
  await sandbox.delete();
}
