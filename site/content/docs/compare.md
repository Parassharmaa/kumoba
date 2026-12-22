---
title: kumoba vs E2B, Docker, Firecracker and other sandboxes
description: How kumoba compares with E2B, Daytona, microsandbox, Docker, Firecracker and Lume on isolation, hosting, macOS, desktop, network and secrets.
---

kumoba runs each sandbox as a VM with its own kernel on machines you run yourself (an Apple silicon Mac or a Linux server with KVM), with no account, and its default image has a Linux desktop that agents drive with plain CLI commands while you watch in your browser.

For help deploying on your own servers, see [enterprise support and LTS](/enterprise). For AWS, [estimate monthly costs](/enterprise/aws).

[Kumoba vs E2B in detail](/alternatives/e2b) · [Kumoba vs Daytona v2 in detail](/alternatives/daytona)

## At a glance

| | kumoba | E2B | Daytona v2 | microsandbox | Docker containers | Firecracker | Lume |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Isolation | VM with its own kernel | Firecracker microVM per sandbox | Linux on Firecracker VMs, Windows and GPU on QEMU VMs | microVM with its own Linux kernel | Containers share the host kernel | microVMs on Linux KVM | VMs on Apple's Virtualization framework |
| Where it runs | Your laptop, servers or cloud | E2B's cloud, or your own hosts | Daytona regions or your own BYOC infrastructure | Your machine; a managed cloud is launching | Any machine with Docker | Linux hosts you set up | Your Mac |
| Self-hosted | Yes, with no account | Yes: E2B Embed, with no E2B account | Attach your compute to the Daytona platform | Yes, with no cloud account | Yes | Yes | Yes |
| Host OS | macOS 14 or later on Apple silicon; Linux with KVM | Embed: Linux with hardware virtualization | BYOC requires amd64 KVM nodes | macOS on Apple silicon; Linux with KVM; Windows | Linux; macOS and Windows with Docker Desktop | Linux with KVM | macOS 13 or later on Apple silicon |
| Guest OS | Linux; macOS on an Apple silicon host with macOS 27 or later | Linux | Linux, Windows, macOS and GPU environments | Linux | Linux and Windows containers | Linux | macOS, Linux |
| Desktop for agents | Built into the default image: CLI commands for screenshot, UI tree, click, type and keys, SDK methods for screenshot, accessibility tree, click, type and keys, and a browser live view | E2B Desktop: Linux desktop with mouse, keyboard and screenshot APIs, streamed over VNC | Computer Use and VNC | A how-to guide sets up a VNC desktop | Not documented | Not documented | Native viewer or VNC; agents act through Cua Driver |
| Network egress control | `open`, `allowlist` (hosts, wildcards, IPs, ports) or `blocked`, changeable while running; every connection logged | On or off, plus allow lists of IPs, ranges and domains and deny lists of IPs and ranges, changeable while running | Allow or block addresses and domains | Public internet by default with private and metadata addresses blocked; allow lists, or no network | `--network none` turns networking off | Not documented | NAT or bridged networking; allow lists not documented |
| Secrets | The guest holds a placeholder; kumobad adds the value to HTTPS requests to the hosts you allow | Stored secrets that the egress proxy injects into matching HTTPS requests | A proxy replaces placeholders for approved destinations | Placeholder in the guest; the value is substituted outside it for allowed hosts | Swarm secrets, mounted as files inside the container | Not documented | Not documented |
| Interfaces | CLI, TypeScript SDK, Rust crate, HTTP API, MCP server, agent skill | JavaScript and Python SDKs, CLI | TypeScript, Python and Go SDKs, CLI and API | CLI; TypeScript, Rust, Python, Go and Ruby SDKs; MCP server; agent skills | CLI, Engine API, Go and Python SDKs | API endpoint on the host (OpenAPI) | CLI, local HTTP API, MCP server |
| License | Apache-2.0 | Apache-2.0 (SDKs and runtime) | Hosted service. BYOC bills enrolled runner cores | Apache-2.0 | Docker Engine: Apache-2.0 | Apache-2.0 | MIT |

"Not documented" means we did not find it in that project's own documentation (December 2026). kumoba is alpha, so its API and CLI may change between 0.x releases.

## kumoba vs E2B

E2B runs agent code in Firecracker microVMs in its cloud, with JavaScript and Python SDKs. Its runtime is Apache-2.0, and E2B Embed runs the whole stack on one Linux machine with hardware virtualization, without an E2B account. Both document egress allow lists, secrets added outside the sandbox and a desktop for computer use. kumoba also runs on an Apple silicon Mac and runs macOS sandboxes there; self-hosted, E2B Embed is one machine by design, while kumoba can spread sandboxes over several hosts with a [fleet](/guide/fleet). E2B documents pausing a sandbox with its memory and forking a running one.

## kumoba vs Daytona

Daytona v2 runs Linux guests on Firecracker and also offers Windows, GPU and dedicated Mac options. Its BYOC installation connects your hosts to Daytona. With Kumoba you run the fleet API and hosts yourself. [Compare deployments and billing](/alternatives/daytona).

## kumoba vs microsandbox

microsandbox is the closest in design: a local runtime for microVMs with their own Linux kernel, on Apple silicon Macs and Linux with KVM, and on Windows too. It builds on libkrun (while kumoba runs its own in-tree Verus-verified Rust VMM), runs OCI images, and starts sandboxes from its SDK without a daemon; a managed cloud is launching. Like kumoba, it documents allow lists and placeholder secrets. kumoba's CLI and TypeScript SDK go through a daemon instead, which gives them one HTTP API, signed browser links and a fleet across hosts, and kumoba ships a [desktop](/guide/desktop) that agents drive from the CLI and macOS sandboxes on a Mac.

## kumoba vs Docker

A Docker container shares the host's kernel, as Docker's own documentation says. A kumoba sandbox is a VM with its own kernel, and comes with [network rules](/guide/network) per sandbox, [secrets](/guide/secrets) the guest never sees and a desktop. For code you trust, a container is often enough and Docker is the simpler choice. Docker also offers Docker Sandboxes, which run coding agents in local microVMs on macOS, Windows and Linux, with a network policy and credentials added by a proxy on the host; they need a Docker sign-in.

## kumoba vs Firecracker

Firecracker is a virtual machine monitor: it uses Linux KVM to boot microVMs and exposes an API, specified in OpenAPI, to configure them. It is a building block (E2B's runtime uses it), so images, network rules and a way to run code in the guest are up to you. kumoba embeds its own in-tree Rust VMM that runs on both Linux KVM and Apple silicon Hypervisor.framework, and adds the daemon, CLI, SDKs, images, network rules, secrets and desktop. If you are building your own sandbox platform on Linux, Firecracker gives you the lower layer.

## kumoba vs Lume

Lume runs macOS and Linux VMs on an Apple silicon Mac with Apple's Virtualization framework, which kumoba also uses for its macOS sandboxes. It builds macOS VMs from Apple's restore images and offers a CLI, a local HTTP API and an MCP server. For macOS VMs alone, Lume does more: it runs on macOS 13 or later and documents shared folders, cloning and SIP changes, while kumoba's macOS sandboxes need macOS 27 on the host, have the live view but not the screenshot and input commands, and support hibernation on the same Mac with APFS. Native macOS guests cannot fork or mount host folders. kumoba fits when the same API should also run Linux sandboxes on Linux servers, with network rules and secrets.

## When to choose something else

- **You don't want to run machines.** kumoba needs a host with hardware virtualization that you install and update. A hosted service such as E2B or Daytona runs that for you.
- **You need macOS but have no Apple silicon Mac.** Daytona offers hosted macOS sandboxes.
- **You only need macOS VMs on your Mac.** Lume covers more of that than kumoba does today.
- **The code is yours and trusted.** A Docker container is simpler.
- **You are building your own sandbox platform on Linux.** Firecracker is the lower layer to build on.
- **You need a Windows host or Windows guests.** microsandbox runs on Windows hosts, and Daytona offers Windows sandboxes. kumoba hosts are macOS and Linux, and its guests are Linux and macOS.
- **You need a stable API now.** kumoba is alpha; pin a version with `KUMOBA_VERSION` if you depend on it.

To try kumoba, see [Getting started](/getting-started). The [FAQ](/faq) and the [security model](/security) go into more detail.

## Sources

Other projects' facts come from their own documentation and repositories, as of December 2026.

- E2B: [README](https://github.com/e2b-dev/E2B), [E2B runtime](https://github.com/e2b-dev/runtime), [E2B Embed](https://github.com/e2b-dev/runtime/blob/main/embed/README.md), [documentation](https://docs.e2b.dev), [internet access](https://docs.e2b.dev/network/internet-access), [secrets](https://docs.e2b.dev/secrets), [computer use](https://docs.e2b.dev/use-cases/computer-use), [CLI](https://docs.e2b.dev/cli), [persistence](https://docs.e2b.dev/sandbox/persistence), [forking](https://docs.e2b.dev/sandbox/fork)
- Daytona v2: [Sandboxes](https://www.daytona.com/docs/sandboxes), [BYOC](https://www.daytona.com/docs/bring-your-own-compute), [Computer Use](https://www.daytona.com/docs/computer-use), [Network limits](https://www.daytona.com/docs/network-limits), [Secrets](https://www.daytona.com/docs/secrets), [Billing](https://www.daytona.com/docs/billing), [v0 migration](https://www.daytona.com/docs/migrate-from-v0)
- microsandbox: [README](https://github.com/superradcompany/microsandbox), [introduction](https://docs.microsandbox.dev/getting-started/introduction), [networking](https://docs.microsandbox.dev/networking/overview), [secrets](https://docs.microsandbox.dev/sandboxes/secrets), [VNC desktop guide](https://docs.microsandbox.dev/how-to/development/vnc-desktop)
- Docker: [Docker Engine](https://docs.docker.com/engine/), [Docker Desktop](https://docs.docker.com/desktop/), [Engine security](https://docs.docker.com/engine/security/), [none network driver](https://docs.docker.com/engine/network/drivers/none/), [Swarm secrets](https://docs.docker.com/engine/swarm/secrets/), [Engine API and SDKs](https://docs.docker.com/reference/api/engine/sdk/), [Docker Sandboxes](https://docs.docker.com/ai/sandboxes/), [Docker Sandboxes isolation](https://docs.docker.com/ai/sandboxes/security/isolation/), [Docker Sandboxes install](https://docs.docker.com/ai/sandboxes/install/), [Docker Sandboxes get started](https://docs.docker.com/ai/sandboxes/get-started/)
- Firecracker: [README](https://github.com/firecracker-microvm/firecracker)
- Lume: [README](https://github.com/trycua/cua/tree/main/libs/lume), [Cua repository and licensing](https://github.com/trycua/cua), [documentation](https://cua.ai/docs/lume), [manage VMs](https://cua.ai/docs/lume/guides/manage-vms), [CLI reference](https://cua.ai/docs/lume/reference/cli), [Cua Driver in a Lume VM](https://cua.ai/docs/cua-driver/guides/vms-and-remote)
