import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";

const page = vi.hoisted(() => ({
  watchOnly: false,
  onConnect: null as null | (() => void),
}));

vi.mock("../../../../crates/kumoba-view/viewer/view.js", () => ({
  connectViewer: (_canvas: unknown, _url: unknown, options: { onConnect: () => void }) => {
    page.onConnect = options.onConnect;
    return { watchOnly: () => page.watchOnly, releaseHeldInput: () => {} };
  },
}));

const viewer = join(import.meta.dirname, "../../../../crates/kumoba-view/viewer");
const body = /<body>([\s\S]*)<\/body>/
  .exec(readFileSync(join(viewer, "index.html"), "utf8"))?.[1]
  ?.replace(/<script[\s\S]*?<\/script>/, "");

async function open(watchOnly: boolean) {
  page.watchOnly = watchOnly;
  page.onConnect = null;
  document.body.innerHTML = body ?? "";
  vi.resetModules();
  await import(join(viewer, "viewer.js"));
  return {
    pull: document.getElementById("pull") as HTMLButtonElement,
    status: document.getElementById("status") as HTMLElement,
  };
}

describe("viewer page", () => {
  it("hides Copy from desktop until the stream connects", async () => {
    const { pull } = await open(false);
    expect(pull.hidden).toBe(true);
  });

  it("shows Copy from desktop on a stream that takes input", async () => {
    const { pull, status } = await open(false);
    page.onConnect?.();
    expect(pull.hidden).toBe(false);
    expect(status.textContent).toBe("");
  });

  it("hides Copy from desktop on a watch-only stream", async () => {
    const { pull, status } = await open(true);
    page.onConnect?.();
    expect(pull.hidden).toBe(true);
    expect(status.textContent).toBe("Watching only");
  });
});
