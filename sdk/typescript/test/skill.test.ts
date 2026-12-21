import { readdirSync, readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { type Io, main, skill } from "../src/cli.js";
import { bytesField, type CommandSpec, missing, parseDefaulted } from "../src/cli-args.js";

const directory = new URL("../../../skills/kumoba/", import.meta.url);
const catalog = JSON.parse(
  readFileSync(new URL("./fixtures/commands.json", import.meta.url), "utf8")
) as { commands: CommandSpec[] };
const references = readdirSync(new URL("references/", directory))
  .filter((file) => file.endsWith(".md"))
  .map((file) => file.slice(0, -".md".length))
  .sort();
const files: [string, string][] = [
  ["SKILL.md", readFileSync(new URL("SKILL.md", directory), "utf8")],
  ...references.map((name): [string, string] => [
    `references/${name}.md`,
    readFileSync(new URL(`references/${name}.md`, directory), "utf8"),
  ]),
];
const LOCAL = new Set(["help", "version", "skill"]);

function frontmatter(text: string): Record<string, string> {
  const match = /^---\n([\s\S]*?)\n---\n/.exec(text);
  if (!match) throw new Error("SKILL.md does not start with a --- frontmatter block");
  const fields: Record<string, string> = {};
  for (const line of (match[1] as string).split("\n")) {
    const field = /^([a-z][a-z-]*): (.+)$/.exec(line);
    if (!field) throw new Error(`frontmatter line is not "key: value": ${line}`);
    fields[field[1] as string] = field[2] as string;
  }
  return fields;
}

const FENCE = /^[ \t]*```[a-z]*\n([\s\S]*?)^[ \t]*```$/gm;

function codeOf(markdown: string): { code: string; complete: boolean }[] {
  const blocks = [...markdown.matchAll(FENCE)].map((match) => ({
    code: match[1] as string,
    complete: true,
  }));
  const prose = markdown.replace(FENCE, "");
  const spans = [...prose.matchAll(/(`+)([\s\S]+?)\1/g)].map((match) => ({
    code: match[2] as string,
    complete: false,
  }));
  return [...blocks, ...spans];
}

function commandLines(code: string): string[][] {
  const segments: string[][] = [];
  let tokens: string[] = [];
  let token: string | undefined;
  let quote: string | undefined;
  const endToken = () => {
    if (token !== undefined) tokens.push(token);
    token = undefined;
  };
  const endSegment = () => {
    endToken();
    if (tokens.length > 0) segments.push(tokens);
    tokens = [];
  };
  for (let index = 0; index < code.length; index += 1) {
    const char = code[index] as string;
    if (quote !== undefined) {
      if (char === quote) quote = undefined;
      else token = (token ?? "") + char;
    } else if (char === "'" || char === '"') {
      quote = char;
      token ??= "";
    } else if (char === "#" && token === undefined) {
      while (index + 1 < code.length && code[index + 1] !== "\n") index += 1;
    } else if ("|;&()`\n".includes(char)) {
      endSegment();
    } else if (char === " " || char === "\t") {
      endToken();
    } else {
      token = (token ?? "") + char;
    }
  }
  endSegment();
  return segments.flatMap((segment) => {
    const start = segment.indexOf("kumoba");
    const name = segment[start + 1];
    return start < 0 || name === undefined || !/^[a-z][a-z-]*$/.test(name)
      ? []
      : [segment.slice(start + 1)];
  });
}

const lines = files.flatMap(([file, text]) =>
  codeOf(text).flatMap(({ code, complete }) =>
    commandLines(code).map((line) => ({ file, line, complete }))
  )
);

describe("agent skill", () => {
  it("has frontmatter that agents accept", () => {
    const text = files[0]?.[1] as string;
    const fields = frontmatter(text);
    expect(Object.keys(fields).sort()).toEqual(["description", "name"]);
    expect(fields.name).toBe("kumoba");
    expect(fields.name).toMatch(/^[a-z0-9]+(-[a-z0-9]+)*$/);
    const description = fields.description as string;
    expect(description.length).toBeGreaterThan(0);
    expect(description.length).toBeLessThanOrEqual(1024);
    expect(description).not.toMatch(/[<>]|: | #|^["'[{&*!|>%@`]/);
    expect(text.split("\n").length).toBeLessThan(500);
  });

  it("names only commands and options the CLI has", () => {
    expect(lines.length).toBeGreaterThan(40);
    for (const { file, line, complete } of lines) {
      let [name, ...tokens] = line as [string, ...string[]];
      if (name === "browser") name = `browser-${tokens.shift()}`;
      const where = `${file}: kumoba ${line.join(" ")}`;
      if (name === "skill") {
        if (tokens[0] !== undefined) expect(references, where).toContain(tokens[0]);
        continue;
      }
      if (LOCAL.has(name) || name === "commands") continue;
      const spec = catalog.commands.find((command) => command.name === name);
      expect(spec, where).toBeDefined();
      const values = tokens.map((token) =>
        token.startsWith("@") || /^[a-zA-Z][\w.]*=@[^-]/.test(token)
          ? token.replace(/@.*$/, "@-")
          : token
      );
      const parsed = parseDefaulted(
        spec as CommandSpec,
        values,
        () => Buffer.from("[]"),
        "sbx-default"
      );
      if (bytesField(spec as CommandSpec)) parsed.bytes ??= Buffer.from("piped");
      if (complete && !parsed.help) expect(missing(spec as CommandSpec, parsed), where).toEqual([]);
    }
  });

  it("points only at references that exist", () => {
    for (const [file, text] of files) {
      for (const match of text.matchAll(/references\/([a-z-]+)\.md/g)) {
        expect(references, file).toContain(match[1]);
      }
    }
  });

  it("ends every file with one newline", () => {
    for (const [file, text] of files) expect(text, file).toMatch(/[^\n]\n$/);
  });
});

describe("kumoba skill", () => {
  const run = async (argv: string[]) => {
    const out: string[] = [];
    const err: string[] = [];
    const io = {
      env: { KUMOBA_URL: "unix:///nonexistent/kumobad.sock", KUMOBA_TOKEN: "t" },
      stdout: (chunk: string | Uint8Array) => out.push(String(chunk)),
      stderr: (chunk: string) => err.push(chunk),
    } as unknown as Io;
    return { code: await main(argv, io), out: out.join(""), err: err.join("") };
  };

  it("prints the skill and its references without a daemon", async () => {
    for (const [file, text] of files) {
      const argv = file === "SKILL.md" ? ["skill"] : ["skill", file.slice(11, -3)];
      expect(await run(argv)).toEqual({ code: 0, out: text, err: "" });
      expect(skill(argv[1])).toBe(text);
    }
  });

  it("names the closest reference for a mistyped one", async () => {
    expect(await run(["skill", "netwrk"])).toEqual({
      code: 2,
      out: "",
      err: "kumoba: unknown skill reference netwrk [usage]\nhint: did you mean `kumoba skill network`? `kumoba help` lists commands\n",
    });
    expect((await run(["skill", "token=s3cret!"])).err).toBe(
      `kumoba: unknown skill reference [usage]\nhint: the references are ${references.join(", ")}. \`kumoba help\` lists commands\n`
    );
  });
});
