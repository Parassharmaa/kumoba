import { randomUUID } from "node:crypto";
import { constants } from "node:fs";
import { access, lstat, open, rename, unlink } from "node:fs/promises";
import { dirname, isAbsolute, sep } from "node:path";
import { addAbortSignal, type Readable } from "node:stream";
import { abortedError } from "./http.js";

async function destination(path: string) {
  const stat = await lstat(path).catch((error: NodeJS.ErrnoException) => {
    if (error.code !== "ENOENT") throw error;
    return undefined;
  });
  if (!stat) return undefined;
  if (!stat.isFile()) throw new Error("expected a regular file");
  if (!(stat.mode & 0o222)) throw new Error("file is read-only");
  await access(path, constants.W_OK);
  return stat;
}

export function downloadPath(path: string): string {
  return isAbsolute(path) ? path : `${process.cwd()}${sep}${path}`;
}

/** Publish only a complete, closed download. The caller supplies a size-checked stream. */
export async function saveDownload(download: Readable, output: string, signal?: AbortSignal) {
  const path = downloadPath(output);
  // The HTTP stream can fail while we open the file. The async iterator rethrows it.
  download.once("error", () => {});
  if (signal) addAbortSignal(signal, download);
  let staged: string | undefined;
  try {
    const previous = await destination(path);
    const temporary = `${dirname(path)}${sep}.kumoba-${randomUUID()}`;
    const file = await open(temporary, "wx", previous ? 0o600 : 0o666);
    staged = temporary;
    try {
      await file.writeFile(download);
      if (previous) await file.chmod(previous.mode & 0o777);
    } finally {
      await file.close();
    }
    const current = await destination(path);
    if (
      previous?.ino !== current?.ino ||
      previous?.dev !== current?.dev ||
      previous?.mode !== current?.mode
    ) {
      throw new Error("destination changed during download");
    }
    if (signal?.aborted) throw abortedError(signal);
    await rename(temporary, path);
    staged = undefined;
  } catch (error) {
    if (signal?.aborted) throw abortedError(signal);
    throw error;
  } finally {
    download.destroy();
    if (staged) await unlink(staged);
  }
}
