import { ChatOpenAI } from "@langchain/openai";
import { Kumoba } from "kumoba";
import { createAgent } from "langchain";
import { createTools } from "./tools.ts";

const kumoba = Kumoba.fromEnv();
const sandbox = await kumoba.create({
  image: "default",
  user: "kumoba",
  network: "blocked",
  labels: { example: "langchain" },
});

try {
  const agent = createAgent({
    model: new ChatOpenAI({ model: "gpt-6.1-sol", useResponsesApi: true }),
    tools: createTools(sandbox),
    systemPrompt:
      "You can run code in an isolated Linux VM with the run_code, write_file and read_file tools.",
  });
  const result = await agent.invoke({
    messages: [
      {
        role: "user",
        content:
          "Write a Python script to /workspace/primes.py that prints the first 20 prime numbers, run it, and tell me the output.",
      },
    ],
  });
  console.log(result.messages.at(-1)?.content);
} finally {
  await sandbox.delete();
}
