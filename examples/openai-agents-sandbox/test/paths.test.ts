import { execFile } from "node:child_process";
import { mkdir, mkdtemp, realpath, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import { Manifest, SandboxPathResolutionError } from "@openai/agents/sandbox";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { type GuestCommand, resolveGuestPath } from "../src/paths.ts";

const exec = promisify(execFile);

const local: GuestCommand = async ([program = "", ...args]) => {
  try {
    const { stdout, stderr } = await exec(program, args);
    return { exitCode: 0, stdout, stderr };
  } catch (error) {
    const failed = error as { code?: number; stdout?: string; stderr?: string };
    return { exitCode: failed.code ?? 1, stdout: failed.stdout ?? "", stderr: failed.stderr ?? "" };
  }
};

describe("resolveGuestPath with the real resolver script", () => {
  let base = "";
  let root = "";
  let outside = "";
  let manifest: Manifest;

  beforeAll(async () => {
    base = await realpath(await mkdtemp(join(tmpdir(), "kumoba-paths-")));
    root = join(base, "workspace");
    outside = join(base, "outside");
    await mkdir(join(root, "src"), { recursive: true });
    await mkdir(outside);
    await symlink(outside, join(root, "out-link"));
    await symlink("src", join(root, "src-link"));
    await symlink("nonexist/../out-link", join(root, "tricky"));
    await symlink("missing-target", join(root, "dangling"));
    manifest = new Manifest({ root });
  });

  afterAll(async () => {
    await rm(base, { recursive: true, force: true });
  });

  it("returns paths inside the workspace, existing or not", async () => {
    expect(await resolveGuestPath(manifest, "src", false, local)).toBe(join(root, "src"));
    expect(await resolveGuestPath(manifest, "new/dir/file.txt", true, local)).toBe(
      join(root, "new/dir/file.txt")
    );
    expect(await resolveGuestPath(manifest, "src-link/a.py", true, local)).toBe(
      join(root, "src/a.py")
    );
    expect(await resolveGuestPath(manifest, "dangling", true, local)).toBe(
      join(root, "missing-target")
    );
    expect(await resolveGuestPath(manifest, undefined, false, local)).toBe(root);
  });

  it("refuses a symlink out of the workspace", async () => {
    await expect(resolveGuestPath(manifest, "out-link/x", true, local)).rejects.toBeInstanceOf(
      SandboxPathResolutionError
    );
  });

  it("refuses a link whose target climbs out of a missing directory", async () => {
    await expect(resolveGuestPath(manifest, "tricky/x", true, local)).rejects.toBeInstanceOf(
      SandboxPathResolutionError
    );
  });

  it("allows a granted path and refuses writes to a read-only grant", async () => {
    const granted = new Manifest({ root, extraPathGrants: [{ path: outside, readOnly: true }] });
    expect(await resolveGuestPath(granted, join(outside, "a"), false, local)).toBe(
      join(outside, "a")
    );
    await expect(resolveGuestPath(granted, join(outside, "a"), true, local)).rejects.toBeInstanceOf(
      Error
    );
  });
});
