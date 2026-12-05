import { Agent, computerTool, run } from "@openai/agents";
import { Kumoba } from "kumoba";
import { createComputer } from "./tools.ts";

const kumoba = Kumoba.fromEnv();
const sandbox = await kumoba.create({
  image: "default",
  user: "kumoba",
  network: { allow: ["example.com"] },
  labels: { example: "openai-agents-computer" },
});

try {
  const computer = await createComputer(sandbox);
  const view = await sandbox.desktop.liveView({ watchOnly: true });
  console.log(`Watch the desktop: ${view.url ?? view.path}`);
  await sandbox.run(["kumoba-browse", "https://example.com"]);

  const agent = new Agent({
    name: "Browser",
    instructions: "You use a Linux desktop through the computer tool.",
    model: "gpt-6.2-sol",
    tools: [computerTool({ computer })],
  });
  const result = await run(
    agent,
    "Chromium is open on example.com. Scroll down and tell me in one sentence what the page says the domain is for.",
    { maxTurns: 20 }
  );
  console.log(result.finalOutput);
} finally {
  await sandbox.delete();
}
