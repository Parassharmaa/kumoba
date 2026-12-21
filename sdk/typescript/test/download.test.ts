import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { open } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Readable } from "node:stream";
import { expect, it, vi } from "vitest";
import { saveDownload } from "../src/download.js";

vi.mock("node:fs/promises", async (load) => {
  const fs = await load<typeof import("node:fs/promises")>();
  return { ...fs, open: vi.fn(fs.open) };
});

it("removes a staged download from its original directory even if cwd changes", async () => {
  const cwd = process.cwd();
  const dir = mkdtempSync(join(tmpdir(), "kumoba-cwd-"));
  try {
    process.chdir(dir);
    async function* interrupted() {
      yield Buffer.from("partial");
      process.chdir(cwd);
      throw new Error("transfer interrupted");
    }
    await expect(saveDownload(Readable.from(interrupted()), "out")).rejects.toThrow(
      "transfer interrupted"
    );
    expect(readdirSync(dir)).toEqual([]);
  } finally {
    process.chdir(cwd);
    rmSync(dir, { recursive: true, force: true });
  }
});

it("preserves the original if closing the staged file fails", async () => {
  const dir = mkdtempSync(join(tmpdir(), "kumoba-close-"));
  const path = join(dir, "out");
  try {
    writeFileSync(path, "previous");
    const fs = await vi.importActual<typeof import("node:fs/promises")>("node:fs/promises");
    vi.mocked(open).mockImplementationOnce(async (...args) => {
      const file = await fs.open(...args);
      const close = file.close.bind(file);
      file.close = async () => {
        await close();
        throw new Error("close failed");
      };
      return file;
    });
    await expect(saveDownload(Readable.from([Buffer.from("new")]), path)).rejects.toThrow(
      "close failed"
    );
    expect(readFileSync(path, "utf8")).toBe("previous");
    expect(readdirSync(dir)).toEqual(["out"]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
