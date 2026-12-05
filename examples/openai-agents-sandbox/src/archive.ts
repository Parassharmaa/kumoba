import {
  DEFAULT_SANDBOX_ARCHIVE_LIMITS,
  resolveSandboxArchiveLimits,
  SandboxArchiveError,
  type SandboxArchiveLimits,
} from "@openai/agents/sandbox";

const BLOCK = 512;
const MEMBER_TYPES = new Set(["0", "\0", "5", "7"]);

function field(header: Uint8Array, offset: number, length: number): string {
  const bytes = header.subarray(offset, offset + length);
  const end = bytes.indexOf(0);
  return new TextDecoder().decode(end === -1 ? bytes : bytes.subarray(0, end));
}

function octal(header: Uint8Array, offset: number, length: number, name: string): number {
  const text = field(header, offset, length).trim();
  if (!/^[0-7]+$/.test(text)) {
    throw new SandboxArchiveError(`Workspace archive has an unreadable size for ${name}.`);
  }
  return Number.parseInt(text, 8);
}

function paxPath(data: Uint8Array): string | undefined {
  const text = new TextDecoder().decode(data);
  let offset = 0;
  let path: string | undefined;
  while (offset < text.length) {
    const space = text.indexOf(" ", offset);
    const length = Number.parseInt(text.slice(offset, space), 10);
    if (space === -1 || !Number.isInteger(length) || length <= 0) {
      throw new SandboxArchiveError("Workspace archive has an unreadable pax header.");
    }
    const record = text.slice(space + 1, offset + length - 1);
    if (record.startsWith("path=")) path = record.slice(5);
    offset += length;
  }
  return path;
}

function assertSafeName(name: string): void {
  const segments = name.split("/");
  if (name.startsWith("/") || segments.includes("..")) {
    throw new SandboxArchiveError(`Workspace archive member escapes the workspace: ${name}`);
  }
}

export function validateWorkspaceArchive(
  bytes: Uint8Array,
  limits: SandboxArchiveLimits | null | undefined
): void {
  const resolved = resolveSandboxArchiveLimits(limits);
  if (resolved?.maxInputBytes != null && bytes.byteLength > resolved.maxInputBytes) {
    throw new SandboxArchiveError(
      `Workspace archive is ${bytes.byteLength} bytes, over the ${resolved.maxInputBytes} byte limit.`
    );
  }
  let members = 0;
  let extracted = 0;
  let longName: string | undefined;
  let pax: string | undefined;
  let offset = 0;
  while (offset + BLOCK <= bytes.byteLength) {
    const header = bytes.subarray(offset, offset + BLOCK);
    if (header.every((byte) => byte === 0)) return;
    const type = String.fromCharCode(header[156] ?? 0);
    const prefix = field(header, 345, 155);
    const headerName = prefix ? `${prefix}/${field(header, 0, 100)}` : field(header, 0, 100);
    const size = octal(header, 124, 12, headerName);
    const dataStart = offset + BLOCK;
    const data = bytes.subarray(dataStart, dataStart + size);
    if (data.byteLength !== size) {
      throw new SandboxArchiveError(`Workspace archive is cut off inside ${headerName}.`);
    }
    offset = dataStart + Math.ceil(size / BLOCK) * BLOCK;
    if (type === "L") {
      longName = field(data, 0, data.byteLength);
      continue;
    }
    if (type === "x") {
      pax = paxPath(data);
      continue;
    }
    if (type === "g") continue;
    const name = pax ?? longName ?? headerName;
    longName = undefined;
    pax = undefined;
    assertSafeName(name);
    if (!MEMBER_TYPES.has(type)) {
      throw new SandboxArchiveError(
        `Workspace archive member ${name} is a link or special file, which hydrateWorkspace refuses.`
      );
    }
    members += 1;
    extracted += size;
    if (resolved?.maxMembers != null && members > resolved.maxMembers) {
      throw new SandboxArchiveError(
        `Workspace archive has more than ${resolved.maxMembers} members.`
      );
    }
    if (resolved?.maxExtractedBytes != null && extracted > resolved.maxExtractedBytes) {
      throw new SandboxArchiveError(
        `Workspace archive extracts to more than ${resolved.maxExtractedBytes} bytes.`
      );
    }
  }
  throw new SandboxArchiveError("Workspace archive ends without a closing block.");
}

export function archiveReadLimit(limits: SandboxArchiveLimits | null | undefined): number {
  const resolved = resolveSandboxArchiveLimits(limits);
  if (resolved === null) return DEFAULT_SANDBOX_ARCHIVE_LIMITS.maxInputBytes ?? 0;
  return resolved.maxInputBytes ?? Number.MAX_SAFE_INTEGER;
}
