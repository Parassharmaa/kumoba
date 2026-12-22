import type { Node, Root } from "fumadocs-core/page-tree";
import { repoUrl, siteUrl, version } from "./repo";
import { alternatives, solutions, topicPath, pages } from "./field-pages";
import { source } from "./source";

const intro = `# kumoba

> Fast sandboxes for AI agents. Each sandbox is a real VM with its own kernel. Linux sandboxes run on Kumoba's built-in, Verus-verified Rust VMM and boot in under a second on an Apple silicon Mac or a Linux machine with KVM; on an Apple silicon Mac a sandbox can also run macOS, through Apple's Virtualization framework. It is self-hosted: one daemon on your laptop, your servers or your cloud, with no account and no hosted service. The default image comes with a Linux desktop and Chromium that an agent can see and use.

Version ${version}, alpha, Apache-2.0. Source: ${repoUrl}

- Install: \`curl -fsSL ${siteUrl}/install.sh | bash\`, start the daemon with \`kumobad\`, then \`kumoba run -- python3 -c 'print(1)'\` runs code in a fresh VM that is deleted afterwards.
- Interfaces: the \`kumoba\` CLI (\`kumoba commands --json\` lists every command with its JSON Schema), the TypeScript SDK (npm package \`kumoba\`), the Rust crate \`kumoba\` and the kumobad HTTP API.
- MCP server: \`kumoba mcp\`, or \`npx -y kumoba mcp\`, serves the daemon's commands as tools to Claude Code, Claude Desktop, Cursor, VS Code, Codex and other MCP clients over stdio, with screenshots returned as images. Setup: ${siteUrl}/guide/mcp
- Agent skill: \`npx skills add Parassharmaa/kumoba\`, or have the agent run \`kumoba skill\`. It teaches Claude Code, Codex, Cursor and other coding agents to use sandboxes, network rules, secrets and the desktop.
- Computer use: \`kumoba screenshot\`, \`kumoba ui-tree\`, \`kumoba click\`, \`kumoba type\` and \`kumoba key\` drive the sandbox desktop from any agent with a shell, while a person watches it live in the browser.
- Safety & formal verification: per-sandbox egress allowlists, secrets the guest never sees (the host swaps a placeholder for the real value on the way out), a log of every connection, and 828 Verus SMT proofs checked in CI covering VMM memory/DMA, host-folder confinement, snapshots, egress blocks and secret redaction (${siteUrl}/verification).
- Platforms: Apple silicon Macs with macOS 14 or later, and Linux on x86_64 or arm64 with /dev/kvm. macOS sandboxes need an Apple silicon Mac with macOS 27 or later.
- Paid deployment pilots, upgrade help and long-term support by agreement: ${siteUrl}/enterprise. Model self-hosted infrastructure costs: ${siteUrl}/enterprise/aws.
${[...solutions, ...alternatives].map((id) => `- [${pages[id].title[0]}](${siteUrl}${topicPath(id)}): ${pages[id].link[0]}`).join("\n")}
- Every docs page below is plain Markdown at its URL. The whole documentation as one file: ${siteUrl}/llms-full.txt
`;

function text(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function describe(url: string): string {
  const page = source.getPages("en").find((candidate) => candidate.url === url);
  const description = page?.data.description?.trim();
  return description ? `: ${description}` : "";
}

function link(url: string, name: string): string {
  return `- [${name}](${siteUrl}${url}.md)${describe(url)}`;
}

function walk(nodes: Node[], sections: { title: string; lines: string[] }[]) {
  for (const node of nodes) {
    if (node.type === "separator") {
      sections.push({ title: text(node.name) || "Documentation", lines: [] });
    } else if (node.type === "page") {
      if (sections.length === 0) sections.push({ title: "Documentation", lines: [] });
      sections[sections.length - 1].lines.push(link(node.url, text(node.name)));
    } else if (node.type === "folder") {
      if (node.index) walk([node.index], sections);
      walk(node.children, sections);
    }
  }
}

export function llmsIndex(): string {
  const tree: Root = source.getPageTree("en");
  const sections: { title: string; lines: string[] }[] = [];
  walk(tree.children, sections);
  const body = sections
    .filter((section) => section.lines.length > 0)
    .map((section) => {
      const title = section.title === "Project" ? "Optional" : section.title;
      return `## ${title}\n\n${section.lines.join("\n")}`;
    })
    .join("\n\n");
  return `${intro}\n${body}\n`;
}
