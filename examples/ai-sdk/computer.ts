import { openai } from "@ai-sdk/openai";
import { generateText, isStepCount } from "ai";
import { Kumoba } from "kumoba";
import { createComputerTool } from "./tools.ts";

const kumoba = Kumoba.fromEnv();
const sandbox = await kumoba.create({
  image: "default",
  user: "kumoba",
  network: { allow: ["example.com"] },
  labels: { example: "ai-sdk-computer" },
});

try {
  await sandbox.desktop.start();
  const view = await sandbox.desktop.liveView({ watchOnly: true });
  console.log(`Watch the desktop: ${view.url ?? view.path}`);
  await sandbox.run(["kumoba-browse", "https://example.com"]);

  const { text } = await generateText({
    model: openai("gpt-6.2-sol"),
    tools: { computer: createComputerTool(sandbox) },
    stopWhen: isStepCount(20),
    prompt:
      "Chromium is open on example.com. Scroll down and tell me in one sentence what the page says the domain is for.",
  });
  console.log(text);
} finally {
  await sandbox.delete();
}
