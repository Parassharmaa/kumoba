import { readFileSync } from "node:fs";

export const VERSION: string = (
  JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as {
    version: string;
  }
).version;

export const plainWord = (token: string): boolean => /^[A-Za-z0-9_./:-]{1,64}$/.test(token);

export type ErrorEntry = {
  code: string;
  reason?: string;
  meaning: string;
  next: string;
  withoutId?: string;
};

export const ERROR_TABLE: ErrorEntry[] = JSON.parse(
  readFileSync(new URL("./cli-spec/errors.json", import.meta.url), "utf8")
) as ErrorEntry[];

export type Failure = {
  exit: number;
  status?: number;
  code: string;
  reason?: string;
  message: string;
  retryAfter?: number;
  suggestion?: string;
};

export type Context = {
  command?: string;
  id?: string;
  idFromEnv?: boolean;
  tokenSource?: string;
};

const ANY_TOKEN = "KUMOBA_TOKEN, KUMOBA_TOKEN_FILE or $KUMOBA_HOME/token";

function lookup(code: string, reason: string | undefined): ErrorEntry | undefined {
  return (
    ERROR_TABLE.find(
      (entry) => entry.code === code && entry.reason !== undefined && entry.reason === reason
    ) ?? ERROR_TABLE.find((entry) => entry.code === code && entry.reason === undefined)
  );
}

export function hint(failure: Failure, context: Context): string | undefined {
  const entry = lookup(failure.code, failure.reason);
  if (!entry) return undefined;
  const id = context.id !== undefined && plainWord(context.id) ? context.id : undefined;
  const template = id === undefined && entry.withoutId !== undefined ? entry.withoutId : entry.next;
  let next: string;
  if (context.command !== undefined) next = template.replaceAll("<command>", context.command);
  else if (template.includes("<command>")) next = "`kumoba help` lists commands";
  else next = template;
  const retry = failure.retryAfter === undefined ? "shortly" : `in ${String(failure.retryAfter)} s`;
  next = next
    .replaceAll("<retry>", retry)
    .replaceAll("<version>", VERSION)
    .replaceAll("<token>", context.tokenSource ?? ANY_TOKEN);
  if (id !== undefined && context.idFromEnv === true && failure.code === "not_found") {
    next = `KUMOBA_SANDBOX=${id} is not a sandbox on this daemon; unset it, or set it to one \`kumoba list\` shows`;
  } else if (id !== undefined) next = next.replaceAll("<id>", id);
  return failure.suggestion === undefined ? next : `${failure.suggestion} ${next}`;
}

const LINE_LIMIT = 1000;

function printable(line: string): string {
  const clean = line.replace(/\p{Cc}/gu, " ");
  const characters = [...clean];
  return characters.length > LINE_LIMIT ? `${characters.slice(0, LINE_LIMIT).join("")}...` : clean;
}

export function plain(failure: Failure, hintText: string | undefined): string {
  const [first, ...more] = failure.message.split("\n").map(printable);
  const lines = [
    `kumoba: ${first ?? ""} [${failure.code}]`,
    ...more.map((line) => (line === "" ? "" : `  ${line}`)),
  ];
  if (hintText !== undefined) lines.push(`hint: ${printable(hintText)}`);
  return `${lines.join("\n")}\n`;
}

export function json(failure: Failure, hintText: string | undefined): string {
  return `${JSON.stringify({
    error: {
      code: failure.code,
      ...(failure.reason === undefined ? {} : { reason: failure.reason }),
      message: failure.message,
      ...(hintText === undefined ? {} : { hint: hintText }),
      ...(failure.status === undefined ? {} : { status: failure.status }),
    },
  })}\n`;
}

export function errorsHelp(): string {
  const lines = [
    "Errors",
    "",
    "On failure kumoba prints `kumoba: <message> [<code>]` on stderr, then `hint: <next step>`.",
    "With --json anywhere before --, it prints one JSON object on stderr instead:",
    '  {"error":{"code":"...","reason":"...","message":"...","hint":"...","status":404}}',
    "reason is set when one code covers several cases, and status when kumobad answered.",
    "A message of several lines, such as a boot failure quoting a log, keeps [<code>] on its",
    "first line and indents the rest by two spaces.",
    "",
  ];
  for (const entry of ERROR_TABLE) {
    const name = entry.reason === undefined ? entry.code : `${entry.code} (${entry.reason})`;
    const next = entry.next
      .replaceAll("<retry>", "after the Retry-After seconds")
      .replaceAll("<version>", "this CLI's version")
      .replaceAll("<token>", ANY_TOKEN);
    lines.push(`  ${name}`, `      ${entry.meaning}`, `      Next: ${next}.`);
  }
  return `${lines.join("\n")}\n`;
}

export function distance(left: string, right: string): number {
  const a = [...left];
  const b = [...right];
  const table = Array.from({ length: a.length + 1 }, (_, i) =>
    Array.from({ length: b.length + 1 }, (_, j) => (i === 0 ? j : j === 0 ? i : 0))
  );
  const at = (i: number, j: number) => (table[i] as number[])[j] as number;
  for (let i = 1; i <= a.length; i += 1) {
    for (let j = 1; j <= b.length; j += 1) {
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      let best = Math.min(at(i - 1, j) + 1, at(i, j - 1) + 1, at(i - 1, j - 1) + cost);
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) {
        best = Math.min(best, at(i - 2, j - 2) + 1);
      }
      (table[i] as number[])[j] = best;
    }
  }
  return at(a.length, b.length);
}

export function closest(word: string, candidates: Iterable<string>): string | undefined {
  const length = [...word].length;
  const limit = Math.max(1, Math.floor(length / 4));
  let best: [number, number, string] | undefined;
  for (const candidate of candidates) {
    const prefix =
      (length >= 3 && candidate.startsWith(word)) ||
      ([...candidate].length >= 3 && word.startsWith(candidate));
    const far = distance(word, candidate);
    if (!prefix && far > limit) continue;
    const key: [number, number, string] = [prefix ? 0 : 1, far, candidate];
    if (
      best === undefined ||
      key[0] < best[0] ||
      (key[0] === best[0] && (key[1] < best[1] || (key[1] === best[1] && key[2] < best[2])))
    ) {
      best = key;
    }
  }
  return best?.[2];
}
