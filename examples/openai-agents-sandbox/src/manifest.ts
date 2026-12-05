import { execFile } from "node:child_process";
import { lstat, mkdtemp, readdir, readFile, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, posix, resolve } from "node:path";
import { promisify } from "node:util";
import { UserError } from "@openai/agents";
import {
  type Entry,
  type GitRepo,
  isMount,
  type Manifest,
  Permissions,
  SandboxUnsupportedFeatureError,
} from "@openai/agents/sandbox";
import {
  isHostPathWithinRoot,
  sandboxPathGrantHostPath,
} from "@openai/agents-core/sandbox/internal";

const run = promisify(execFile);
const COMMIT_REF = /^[0-9a-f]{7,40}$/i;

export type GuestWriter = {
  mkdir(path: string): Promise<void>;
  write(path: string, content: string | Uint8Array): Promise<void>;
  chmod(path: string, mode: string): Promise<void>;
};

export function unsupported(
  feature: string,
  message: string,
  details: Record<string, unknown> = {}
): SandboxUnsupportedFeatureError {
  return new SandboxUnsupportedFeatureError(`KumobaSandboxClient ${message}`, {
    provider: "kumoba",
    feature,
    ...details,
  });
}

export function assertManifestSupported(manifest: Manifest): void {
  if (manifest.users.length > 0) {
    throw unsupported(
      "manifest.users",
      "does not create manifest users; use a user the image already has, with runAs or the user option."
    );
  }
  if (manifest.groups.length > 0) {
    throw unsupported("manifest.groups", "does not create manifest groups.");
  }
  for (const { logicalPath, entry } of manifest.iterEntries()) {
    assertEntrySupported(logicalPath, entry);
  }
}

export function assertEntrySupported(logicalPath: string, entry: Entry): void {
  if (isMount(entry)) {
    throw unsupported("mount", `does not support mount entries: ${logicalPath}`, {
      path: logicalPath,
    });
  }
  if (entry.group !== undefined) {
    throw unsupported("entry.group", `does not support entry groups: ${logicalPath}`, {
      path: logicalPath,
    });
  }
}

type Upload = { path: string; read: () => Promise<Uint8Array> };

class Materializer {
  readonly #writer: GuestWriter;
  readonly #grants: Manifest["extraPathGrants"];
  readonly #concurrency: number;

  constructor(writer: GuestWriter, grants: Manifest["extraPathGrants"], concurrency: number) {
    this.#writer = writer;
    this.#grants = grants;
    this.#concurrency = Math.max(1, concurrency);
  }

  async entry(target: string, entry: Entry): Promise<void> {
    switch (entry.type) {
      case "dir":
        await this.#writer.mkdir(target);
        break;
      case "file":
        await this.#writer.mkdir(posix.dirname(target));
        await this.#writer.write(target, entry.content);
        break;
      case "local_file": {
        const source = await this.#localSource("local_file", entry.src);
        await this.#writer.mkdir(posix.dirname(target));
        await this.#writer.write(target, await readRegularFile(source));
        break;
      }
      case "local_dir":
        await this.#copyTree(await this.#localSource("local_dir", entry.src), target);
        break;
      case "git_repo":
        await this.#gitRepo(entry, target);
        break;
      default:
        throw unsupported(entry.type, `does not support ${entry.type} entries: ${target}`, {
          path: target,
        });
    }
    if (entry.permissions !== undefined) {
      const mode = new Permissions(entry.permissions).toMode() & 0o7777;
      await this.#writer.chmod(target, mode.toString(8).padStart(4, "0"));
    }
  }

  async #localSource(type: string, src: string): Promise<string> {
    const base = await realpath(process.cwd());
    const source = await realpath(resolve(base, src));
    const grants = await Promise.all(
      this.#grants.map((grant) =>
        realpath(resolve(sandboxPathGrantHostPath(grant))).catch(() => undefined)
      )
    );
    const granted = grants.some(
      (grant) => grant !== undefined && isHostPathWithinRoot(grant, source)
    );
    if (!isHostPathWithinRoot(base, source) && !granted) {
      throw new UserError(
        `${type} source must stay within the working directory or manifest.extraPathGrants: ${source} (base: ${base})`
      );
    }
    return source;
  }

  async #copyTree(source: string, target: string): Promise<void> {
    const info = await lstat(source);
    if (info.isFile()) {
      await this.#writer.mkdir(posix.dirname(target));
      await this.#writer.write(target, await readFile(source));
      return;
    }
    if (!info.isDirectory()) {
      throw new SandboxUnsupportedFeatureError(`not a file or directory: ${source}`, {
        provider: "kumoba",
        source,
      });
    }
    const uploads: Upload[] = [];
    const walk = async (dir: string, guestDir: string): Promise<void> => {
      await this.#writer.mkdir(guestDir);
      for (const child of await readdir(dir, { withFileTypes: true })) {
        const hostPath = join(dir, child.name);
        const guestPath = posix.join(guestDir, child.name);
        if (child.isSymbolicLink()) {
          throw new SandboxUnsupportedFeatureError(
            `local_dir entries do not support symbolic links: ${hostPath}`,
            { provider: "kumoba", source: hostPath }
          );
        }
        if (child.isDirectory()) await walk(hostPath, guestPath);
        else if (child.isFile()) uploads.push({ path: guestPath, read: () => readFile(hostPath) });
      }
    };
    await walk(source, target);
    let next = 0;
    const worker = async (): Promise<void> => {
      for (let item = uploads[next++]; item !== undefined; item = uploads[next++]) {
        await this.#writer.write(item.path, await item.read());
      }
    };
    await Promise.all(Array.from({ length: Math.min(this.#concurrency, uploads.length) }, worker));
  }

  async #gitRepo(entry: GitRepo, target: string): Promise<void> {
    const url =
      entry.repo.includes("://") || entry.repo.startsWith("git@")
        ? entry.repo
        : `https://${entry.host ?? "github.com"}/${entry.repo}.git`;
    const checkout = await mkdtemp(join(tmpdir(), "kumoba-openai-agents-git-"));
    try {
      await cloneRepo(url, checkout, entry.ref);
      const source = entry.subpath === undefined ? checkout : join(checkout, entry.subpath);
      const root = await realpath(checkout);
      const resolved = await realpath(source);
      if (!isHostPathWithinRoot(root, resolved)) {
        throw new SandboxUnsupportedFeatureError(
          `git_repo subpath escapes the repository: ${entry.subpath ?? ""}`,
          { provider: "kumoba", subpath: entry.subpath }
        );
      }
      await this.#copyTree(resolved, target);
    } finally {
      await rm(checkout, { recursive: true, force: true });
    }
  }
}

async function readRegularFile(path: string): Promise<Uint8Array> {
  const info = await lstat(path);
  if (!info.isFile()) {
    throw new SandboxUnsupportedFeatureError(`local_file source must be a regular file: ${path}`, {
      provider: "kumoba",
      source: path,
    });
  }
  return readFile(path);
}

async function cloneRepo(url: string, destination: string, ref: string | undefined): Promise<void> {
  if (ref !== undefined && COMMIT_REF.test(ref)) {
    await run("git", ["init", "-q", destination]);
    await run("git", [
      "-C",
      destination,
      "fetch",
      "-q",
      "--depth",
      "1",
      "--no-tags",
      "--",
      url,
      ref,
    ]);
    await run("git", ["-C", destination, "checkout", "-q", "--detach", "FETCH_HEAD"]);
    return;
  }
  const branch = ref === undefined ? [] : ["--branch", ref];
  await run("git", ["clone", "-q", "--depth", "1", "--no-tags", ...branch, "--", url, destination]);
}

export async function materializeManifest(
  writer: GuestWriter,
  manifest: Manifest,
  concurrency: number
): Promise<void> {
  const materializer = new Materializer(writer, manifest.extraPathGrants, concurrency);
  await writer.mkdir(manifest.root);
  for (const { absolutePath, entry } of manifest.iterEntries()) {
    await materializer.entry(absolutePath, entry);
  }
}
