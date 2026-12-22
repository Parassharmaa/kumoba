<div align="center">

# kumoba

**Fast sandboxes for AI agents.**

Each sandbox is a real VM that boots in under a second, and the default image comes with a desktop your agent can see and use. Run it on your laptop, your servers or your cloud.

[Documentation](https://kumoba.dev) · [日本語](https://kumoba.dev/ja) · [Quick start](#quick-start) · [Enterprise support](https://kumoba.dev/enterprise) · [Changelog](CHANGELOG.md)

[![Release](https://img.shields.io/github/v/release/Parassharmaa/kumoba?sort=semver)](https://github.com/Parassharmaa/kumoba/releases/latest)
[![CI](https://github.com/Parassharmaa/kumoba/actions/workflows/ci.yml/badge.svg)](https://github.com/Parassharmaa/kumoba/actions/workflows/ci.yml)
[![Verus](https://img.shields.io/badge/Verus-828%20proofs-brightgreen)](https://kumoba.dev/verification)
[![npm](https://img.shields.io/npm/v/kumoba?label=npm)](https://www.npmjs.com/package/kumoba)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

<img src="https://raw.githubusercontent.com/Parassharmaa/kumoba/main/docs/assets/demo.gif" alt="Claude Code in a terminal uses a kumoba sandbox desktop with kumoba commands: it opens Chromium, goes to kumoba.dev, finds the live view guide in the docs and answers with the command that opens the live view, while the live view window shows every click." width="820">

</div>

## Why kumoba

- **Your agent gets a computer.** Plain CLI commands take a screenshot, list the buttons on screen, click and type, so any coding agent with a shell can use a Linux desktop with Chromium. You watch every step live in your browser.
- **Real VMs that start fast.** Each sandbox is a hardware-isolated VM with its own kernel, powered by Kumoba's built-in Rust VMM (`kumoba-vmm`) on Linux KVM and Apple silicon. It boots and runs its first command in under a second.
- **Formally verified security boundaries.** Critical isolation code—guest memory layout, virtio DMA rings, host-folder confinement, snapshots, network blocks and streaming secret redaction—is mathematically proved with [Verus](https://kumoba.dev/verification) (828 proof obligations checked in CI on every commit, zero runtime overhead).
- **Safe by default.** Egress allowlists, secrets that never enter the VM, and a log of every connection.
- **Runs where you are.** One daemon on your laptop, your servers or your cloud, with no account and no hosted service. On an Apple silicon Mac, a sandbox can run macOS too.
- **Built for agents.** Every CLI command has a JSON Schema and returns the guest's exit code, and a failed one prints the next command to run.

## Quick start

> [!WARNING]
> Already using kumoba? [Resume hibernated guests and save your work](https://kumoba.dev/guide/upgrade) before replacing the runtime. Older Linux memory snapshots can lose RAM-only state when the guest boots from disk.

You need an Apple silicon Mac with macOS 14 or later, or a Linux machine (x86_64 or arm64) with `/dev/kvm` and `zstd`. On macOS, install `zstd` with `brew install zstd`. The release includes Kumoba's built-in VMM and guest kernel payload. See [all requirements](https://kumoba.dev/getting-started#before-you-begin).

<!-- #region getting-started -->

```sh
curl -fsSL https://kumoba.dev/install.sh | bash   # kumobad, the kumoba CLI and the default image
export PATH="$HOME/.kumoba/bin:$PATH"            # add this to your shell profile
kumobad                                          # the daemon; leave it running
```

In another terminal, run code in a fresh VM, which is deleted afterwards:

```sh
kumoba run -- python3 -c 'import platform; print(platform.platform())'
```

<!-- #endregion getting-started -->

With Nix flakes, you can also run or install `kumobad` and `kumoba` directly with the bundled guest kernel.

```sh
nix run github:Parassharmaa/kumoba#kumobad       # start the daemon
nix run github:Parassharmaa/kumoba -- --version  # or: nix profile install github:Parassharmaa/kumoba
```

## Give your agent a computer

<!-- #region agent-skill -->

Install the kumoba [agent skill](https://agentskills.io) so Claude Code, Codex, Cursor and other agents know how to use sandboxes, the network rules, secrets and the desktop:

```sh
npx skills add Parassharmaa/kumoba   # or have the agent run: kumoba skill
```

<!-- #endregion agent-skill -->

Then give your agent a sandbox's desktop. You start it with the first two commands, and the agent works with the rest, one command at a time. The [desktop guide](https://kumoba.dev/guide/desktop#let-an-agent-drive-the-desktop) has instructions to paste into its `CLAUDE.md` or `AGENTS.md`:

```sh
export KUMOBA_SANDBOX=$(kumoba create --image default --start -q)
kumoba desktop --user kumoba --open                       # starts the desktop and opens the live view
kumoba exec --user kumoba -- kumoba-browse https://kumoba.dev
kumoba screenshot --settle                                # saves a PNG and prints its path
kumoba ui-tree                                            # push button "Send" at 812,440
kumoba click 812 440 && kumoba type "hello" && kumoba key Return
```

## Use it from code

<!-- #region sdk -->

```ts
import { Kumoba } from "kumoba";   // npm install kumoba

const kumoba = new Kumoba();

const once = await kumoba.run("python3 --version");     // fresh VM, deleted afterwards
console.log(once.stdout);

const sandbox = await kumoba.create({ user: "kumoba" });
await sandbox.files.write("/workspace/a.txt", "hello");
console.log((await sandbox.run("cat /workspace/a.txt")).stdout);
await sandbox.delete();
```

`new Kumoba()` finds the daemon by itself. There is also a [Rust library](https://kumoba.dev/rust) and an [HTTP API](https://kumoba.dev/http-api).

<!-- #endregion sdk -->

## How it compares

| | kumoba | Containers (Docker) | Hosted sandboxes (such as E2B) |
| --- | --- | --- | --- |
| Isolation | A VM with its own kernel | One shared kernel | Varies; E2B uses Firecracker VMs |
| Formal verification | [828 Verus proofs in CI](https://kumoba.dev/verification) (VMM, DMA, egress, secrets) | None | Not published |
| Where it runs | Your laptop, servers or cloud | Anywhere Docker runs | The provider's cloud; E2B can also be self-hosted |
| Desktop an agent can use | Built in, with a live view | Not built in | Some offer one, such as E2B Desktop |
| macOS sandboxes | Yes, on Apple silicon | No | Not on E2B |

## Learn more

[Getting started](https://kumoba.dev/getting-started) · [Coding agents](https://kumoba.dev/guide/coding-agents) · [Live desktop](https://kumoba.dev/guide/desktop) · [Network access](https://kumoba.dev/guide/network) · [Secrets](https://kumoba.dev/guide/secrets) · [Formal verification](https://kumoba.dev/verification) · [macOS sandboxes](https://kumoba.dev/guide/macos) · [CLI](https://kumoba.dev/cli) · [How it works](https://kumoba.dev/architecture) · [FAQ](https://kumoba.dev/faq)

kumoba is **alpha**: every release is tested on real VMs, but the API, CLI and image format may change between 0.x releases, so pin a version with `KUMOBA_VERSION`. Bug reports and pull requests are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md), and report security problems as [SECURITY.md](SECURITY.md) describes.

Apache-2.0. `libkrunfw` ships a GPL-2.0 Linux kernel payload. See [NOTICE](NOTICE).

If kumoba is useful to you, a star helps others find it.
