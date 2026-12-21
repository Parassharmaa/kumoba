---
title: kumoba vs E2B, Docker, Firecracker and other sandboxes
description: How kumoba compares with E2B, Daytona, microsandbox, Docker, Firecracker and Lume on isolation, hosting, macOS, desktop, network and secrets.
---

kumoba runs each sandbox as a VM with its own kernel on machines you run yourself (an Apple silicon Mac or a Linux server with KVM), with no account, and its default image has a Linux desktop that agents drive with plain CLI commands while you watch in your browser.

For help deploying on your own servers, see [enterprise support and LTS](/enterprise). For AWS, [estimate monthly costs in Tokyo](/enterprise/aws).

## At a glance

| | kumoba | E2B | Daytona | microsandbox | Docker containers | Firecracker | Lume |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Isolation | VM with its own kernel | Firecracker microVM per sandbox | Linux containers by default; Linux VM, Windows and macOS sandboxes too | microVM with its own Linux kernel | Containers share the host kernel | microVMs on Linux KVM | VMs on Apple's Virtualization framework |
| Where it runs | Your laptop, servers or cloud | E2B's cloud, or your own hosts | Daytona's cloud; your machines can join as runners | Your machine; a managed cloud is launching | Any machine with Docker | Linux hosts you set up | Your Mac |
| Self-hosted | Yes, with no account | Yes: E2B Embed, with no E2B account | Runners only, managed by Daytona's control plane | Yes, with no cloud account | Yes | Yes | Yes |
| Host OS | macOS 14 or later on Apple silicon; Linux with KVM | Embed: Linux with hardware virtualization | Not documented | macOS on Apple silicon; Linux with KVM; Windows | Linux; macOS and Windows with Docker Desktop | Linux with KVM | macOS 13 or later on Apple silicon |
| Guest OS | Linux; macOS on an Apple silicon host with macOS 27 or later | Linux | Linux, Windows, macOS | Linux | Linux and Windows containers | Linux | macOS, Linux |
| Desktop for agents | Built into the default image: CLI commands for screenshot, UI tree, click, type and keys, SDK methods for screenshot, accessibility tree, click, type and keys, and a browser live view | E2B Desktop: Linux desktop with mouse, keyboard and screenshot APIs, streamed over VNC | Computer Use API with VNC, on Linux, Windows and macOS sandboxes | A how-to guide sets up a VNC desktop | Not documented | Not documented | Native viewer or VNC; agents act through Cua Driver |
| Network egress control | `open`, `allowlist` (hosts, wildcards, IPs, ports) or `blocked`, changeable while running; every connection logged | On or off, plus allow lists of IPs, ranges and domains and deny lists of IPs and ranges, changeable while running | IP and domain allowlists, or block all; tier rules apply | Public internet by default with private and metadata addresses blocked; allow lists, or no network | `--network none` turns networking off | Not documented | NAT or bridged networking; allow lists not documented |
| Secrets | The guest holds a placeholder; kumobad adds the value to HTTPS requests to the hosts you allow | Stored secrets that the egress proxy injects into matching HTTPS requests | Placeholder in the sandbox; a proxy swaps in the value for allowed hosts | Placeholder in the guest; the value is substituted outside it for allowed hosts | Swarm secrets, mounted as files inside the container | Not documented | Not documented |
| Interfaces | CLI, TypeScript SDK, Rust crate, HTTP API, MCP server, agent skill | JavaScript and Python SDKs, CLI | Python, TypeScript, Ruby, Go and Java SDKs, CLI, API, MCP server | CLI; TypeScript, Rust, Python, Go and Ruby SDKs; MCP server; agent skills | CLI, Engine API, Go and Python SDKs | API endpoint on the host (OpenAPI) | CLI, local HTTP API, MCP server |
| License | Apache-2.0 | Apache-2.0 (SDKs and runtime) | Hosted service; public repository AGPL-3.0, no longer maintained | Apache-2.0 | Docker Engine: Apache-2.0 | Apache-2.0 | MIT |

"Not documented" means we did not find it in that project's own documentation (December 2026). kumoba is alpha, so its API and CLI may change between 0.x releases.

## kumoba vs E2B

E2B runs agent code in Firecracker microVMs in its cloud, with JavaScript and Python SDKs. Its runtime is Apache-2.0, and E2B Embed runs the whole stack on one Linux machine with hardware virtualization, without an E2B account. Both document egress allow lists, secrets added outside the sandbox and a desktop for computer use. kumoba also runs on an Apple silicon Mac and runs macOS sandboxes there; self-hosted, E2B Embed is one machine by design, while kumoba can spread sandboxes over several hosts with a [fleet](/guide/fleet). E2B documents pausing a sandbox with its memory and forking a running one.

## kumoba vs Daytona

Daytona is a hosted sandbox platform. Its sandboxes are Linux containers by default, with Linux VM, Windows and macOS sandboxes available, and SDKs in five languages. You can attach your own machines as runners, but Daytona's control plane manages them, and its public repository (AGPL-3.0) has not been maintained since June 2026, when core development moved to a private codebase. Daytona's macOS sandboxes run on Daytona-hosted Macs that your organization reserves; kumoba's [macOS sandboxes](/guide/macos) run on your own Mac.

## kumoba vs microsandbox

microsandbox is the closest in design: a local runtime for microVMs with their own Linux kernel, on Apple silicon Macs and Linux with KVM, and on Windows too. It credits libkrun, which kumoba also uses, runs OCI images, and starts sandboxes from its SDK without a daemon; a managed cloud is launching. Like kumoba, it documents allow lists and placeholder secrets. kumoba's CLI and TypeScript SDK go through a daemon instead, which gives them one HTTP API, signed browser links and a fleet across hosts, and kumoba ships a [desktop](/guide/desktop) that agents drive from the CLI and macOS sandboxes on a Mac.

## kumoba vs Docker

A Docker container shares the host's kernel, as Docker's own documentation says. A kumoba sandbox is a VM with its own kernel, and comes with [network rules](/guide/network) per sandbox, [secrets](/guide/secrets) the guest never sees and a desktop. For code you trust, a container is often enough and Docker is the simpler choice. Docker also offers Docker Sandboxes, which run coding agents in local microVMs on macOS, Windows and Linux, with a network policy and credentials added by a proxy on the host; they need a Docker sign-in.

## kumoba vs Firecracker

Firecracker is a virtual machine monitor: it uses Linux KVM to boot microVMs and exposes an API, specified in OpenAPI, to configure them. It is a building block (E2B's runtime uses it), so images, network rules and a way to run code in the guest are up to you. kumoba builds on libkrun instead, which also runs on macOS with Hypervisor.framework, and adds the daemon, CLI, SDKs, images, network rules, secrets and desktop. If you are building your own sandbox platform on Linux, Firecracker gives you the lower layer.

## kumoba vs Lume

Lume runs macOS and Linux VMs on an Apple silicon Mac with Apple's Virtualization framework, which kumoba also uses for its macOS sandboxes. It builds macOS VMs from Apple's restore images and offers a CLI, a local HTTP API and an MCP server. For macOS VMs alone, Lume does more: it runs on macOS 13 or later and documents shared folders, cloning and SIP changes, while kumoba's macOS sandboxes need macOS 27 on the host, have the live view but not the screenshot and input commands, and don't support snapshots or host folder mounts yet. kumoba fits when the same API should also run Linux sandboxes on Linux servers, with network rules and secrets.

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
- Daytona: [README](https://github.com/daytonaio/daytona), [license](https://github.com/daytonaio/daytona/blob/v0.190.0/LICENSE), [sandboxes](https://www.daytona.io/docs/en/sandboxes/), [architecture](https://www.daytona.io/docs/en/architecture/), [regions](https://www.daytona.io/docs/en/regions/), [bring your own compute](https://www.daytona.io/docs/en/bring-your-own-compute/), [network limits](https://www.daytona.io/docs/en/network-limits/), [secrets](https://www.daytona.io/docs/en/secrets/), [computer use](https://www.daytona.io/docs/en/computer-use/), [macOS sandboxes](https://www.daytona.com/docs/macos-sandboxes)
- microsandbox: [README](https://github.com/superradcompany/microsandbox), [introduction](https://docs.microsandbox.dev/getting-started/introduction), [networking](https://docs.microsandbox.dev/networking/overview), [secrets](https://docs.microsandbox.dev/sandboxes/secrets), [VNC desktop guide](https://docs.microsandbox.dev/how-to/development/vnc-desktop)
- Docker: [Docker Engine](https://docs.docker.com/engine/), [Docker Desktop](https://docs.docker.com/desktop/), [Engine security](https://docs.docker.com/engine/security/), [none network driver](https://docs.docker.com/engine/network/drivers/none/), [Swarm secrets](https://docs.docker.com/engine/swarm/secrets/), [Engine API and SDKs](https://docs.docker.com/reference/api/engine/sdk/), [Docker Sandboxes](https://docs.docker.com/ai/sandboxes/), [Docker Sandboxes isolation](https://docs.docker.com/ai/sandboxes/security/isolation/), [Docker Sandboxes install](https://docs.docker.com/ai/sandboxes/install/), [Docker Sandboxes get started](https://docs.docker.com/ai/sandboxes/get-started/)
- Firecracker: [README](https://github.com/firecracker-microvm/firecracker)
- Lume: [README](https://github.com/trycua/cua/tree/main/libs/lume), [Cua repository and licensing](https://github.com/trycua/cua), [documentation](https://cua.ai/docs/lume), [manage VMs](https://cua.ai/docs/lume/guides/manage-vms), [CLI reference](https://cua.ai/docs/lume/reference/cli), [Cua Driver in a Lume VM](https://cua.ai/docs/cua-driver/guides/vms-and-remote)
