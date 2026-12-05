import { posix } from "node:path";
import {
  type Manifest,
  SandboxPathResolutionError,
  WorkspacePathPolicy,
} from "@openai/agents/sandbox";

export type GuestCommand = (
  argv: string[]
) => Promise<{ exitCode: number | null; stdout: string; stderr: string }>;

const REALPATH_SCRIPT = [
  "resolve() {",
  "  p=$1; rest=; n=0",
  "  while :; do",
  '    if [ -L "$p" ]; then',
  "      n=$((n + 1))",
  '      [ "$n" -le 40 ] || return 1',
  '      t=$(readlink "$p") || return 1',
  '      case $t in /*) p=$t ;; *) p=$(dirname "$p")/$t ;; esac',
  "      continue",
  "    fi",
  '    [ -d "$p" ] && break',
  '    b=$(basename "$p")',
  '    if [ "$b" = .. ]; then echo "cannot resolve $1: .. after a missing directory" >&2; return 1; fi',
  "    rest=/$b$rest",
  '    p=$(dirname "$p")',
  "  done",
  '  d=$(cd "$p" && pwd -P) || return 1',
  '  [ "$d" = / ] && d=',
  "  out=$d$rest",
  '  [ -n "$out" ] || out=/',
  "  printf '%s\\n' \"$out\"",
  "}",
  'for a in "$@"; do resolve "$a" || exit 3; done',
].join("\n");

function within(root: string, path: string): boolean {
  return root === "/" || path === root || path.startsWith(`${root}/`);
}

export async function resolveGuestPath(
  manifest: Manifest,
  path: string | undefined,
  forWrite: boolean,
  run: GuestCommand
): Promise<string> {
  const policy = new WorkspacePathPolicy({
    root: manifest.root,
    extraPathGrants: manifest.extraPathGrants,
  });
  const lexical = policy.resolve(path, { forWrite });
  const roots = [manifest.root, ...manifest.extraPathGrants.map((grant) => grant.path)];
  const result = await run(["/bin/sh", "-c", REALPATH_SCRIPT, "resolve", lexical.path, ...roots]);
  const lines = result.stdout.split("\n").filter((line) => line.length > 0);
  if (result.exitCode !== 0 || lines.length !== roots.length + 1) {
    throw new SandboxPathResolutionError(
      `Sandbox path "${path ?? ""}" could not be resolved in the kumoba sandbox: ${result.stderr.trim() || `exit ${String(result.exitCode)}`}`,
      { path: path ?? "", root: manifest.root }
    );
  }
  const [resolved = "", workspace = "", ...grantRoots] = lines.map((line) => posix.normalize(line));
  if (within(workspace, resolved)) return resolved;
  const grant = manifest.extraPathGrants.find((_, index) =>
    within(grantRoots[index] ?? "", resolved)
  );
  if (grant === undefined) {
    throw new SandboxPathResolutionError(
      `Sandbox path "${path ?? ""}" resolves to ${resolved}, outside the workspace root ${manifest.root}.`,
      { path: path ?? "", root: manifest.root, resolved }
    );
  }
  if (forWrite && grant.readOnly) {
    throw new SandboxPathResolutionError(
      `Sandbox path "${path ?? ""}" resolves into the read-only grant ${grant.path}.`,
      { path: path ?? "", grant: grant.path, resolved }
    );
  }
  return resolved;
}
