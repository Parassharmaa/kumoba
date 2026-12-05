import { run } from "@openai/agents";
import { file, Manifest, SandboxAgent } from "@openai/agents/sandbox";
import { KumobaSandboxClient } from "./src/index.ts";

const agent = new SandboxAgent({
  name: "Analyst",
  instructions:
    "Inspect the workspace with the shell before answering. Save what you produce as files in the workspace.",
  defaultManifest: new Manifest({
    entries: {
      "data/sales.csv": file({
        content: "region,amount\nnorth,120\nsouth,80\neast,200\nwest,95\n",
      }),
    },
  }),
});

const client = new KumobaSandboxClient({
  image: "default",
  user: "kumoba",
  network: "blocked",
  labels: { example: "openai-agents-sandbox" },
});

const result = await run(
  agent,
  "Which region sold the most? Compute it with Python, write a short summary to summary.md, and print it.",
  { sandbox: { client } }
);
console.log(result.finalOutput);
