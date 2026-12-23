import type { Node, Root } from "fumadocs-core/page-tree";
import { repoUrl, siteUrl, version } from "./repo";
import { alternatives, solutions, topicPath, pages } from "./field-pages";
import { source } from "./source";

const intro = `# kumoba

> Fast VM sandboxes for AI agents. Each sandbox is an isolated VM with its own kernel, running on kumoba's built-in Rust VMM over Linux KVM or Apple silicon Hypervisor.framework and booting in under a second. On an Apple silicon Mac, sandboxes can also run macOS. Self-hosted on your laptop, servers, or cloud with no account required, and the default Linux image includes Chromium and a desktop your agent can drive.

Version ${version}, alpha, Apache-2.0. Source: ${repoUrl}

- Install: \`curl -fsSL ${siteUrl}/install.sh | bash\`, start the daemon with \`kumobad\`, then run \`kumoba run -- python3 -c 'print(1)'\` to execute code in a fresh VM that is deleted afterwards.
- Interfaces: the \`kumoba\` CLI (\`kumoba commands --json\` lists every command with its JSON Schema), the TypeScript SDK (npm package \`kumoba\`), the Rust crate \`kumoba\`, and the kumobad HTTP API.
- MCP server: \`kumoba mcp\` (or \`npx -y kumoba mcp\`) serves daemon commands as MCP tools over stdio for Claude Code, Claude Desktop, Cursor, VS Code, and Codex, returning screenshots as images. Setup: ${siteUrl}/guide/mcp
- Agent skill: \`npx skills add Parassharmaa/kumoba\` (or \`kumoba skill\`) teaches coding agents to use sandboxes, network policies, secrets, and desktop controls.
- Computer use: \`kumoba screenshot\`, \`kumoba ui-tree\`, \`kumoba click\`, \`kumoba type\`, and \`kumoba key\` drive the sandbox desktop from any agent with a shell while you watch live in the browser.
- Security and verification: per-sandbox egress allowlists, host-held secrets that never enter guest memory, connection logging, and formal Verus proofs checked in CI covering VMM memory/DMA, host-folder confinement, snapshots, egress blocks, and secret redaction (${siteUrl}/verification).
- Platforms: Apple silicon Macs (macOS 14 or later) and Linux (x86_64 or arm64 with \`/dev/kvm\`). macOS sandboxes require macOS 27 or later on Apple silicon.
- Enterprise pilots, upgrade help, and LTS support: ${siteUrl}/enterprise. Self-hosted AWS cost estimator: ${siteUrl}/enterprise/aws.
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
