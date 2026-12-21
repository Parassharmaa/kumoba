---
title: Work in a sandbox
description: "Keep a VM sandbox between commands: create and start it, run commands, copy files in and out, stop or delete it, and export it to another host."
---

Create a sandbox when you need state between commands: installed packages, files, a running server. A sandbox keeps its disk until you delete it, across stops and daemon restarts.

Before you begin, [install kumoba and start `kumobad`](/getting-started).

## Create and start a sandbox

1. Create a sandbox from the `default` image. A label makes it easy to find again:

   ```sh
   id=$(kumoba create --image default --labels project=demo -q)
   ```

   `-q` prints only the id. A new sandbox is stopped.

2. Start it:

   ```sh
   kumoba start "$id"
   ```

3. Find it later by its label:

   ```sh
   kumoba list --label project:demo
   ```

   A filter is written `key:value`, not `key=value` as on create.

## Run commands

For an interactive terminal, use [`kumoba shell`](/guide/shell). For single commands:

```sh
kumoba exec "$id" -- pip install requests
kumoba exec "$id" --cwd /workspace --env DEBUG=1 -- python3 app.py
kumoba exec "$id" --user kumoba -- whoami
```

Commands run as root unless you pass `--user`. The `default` image has a `kumoba` user, which owns the desktop.

> [!TIP]
> **Background processes.** `exec` stops every process the command started when the command ends. To leave a server running, start it with `setsid`:
>
> ```sh
> kumoba exec "$id" -- sh -c 'cd /workspace && setsid python3 -m http.server 8000 > /dev/null 2>&1 < /dev/null &'
> ```

## Move files in and out

```sh
kumoba write-file "$id" --path /workspace/data.csv content=@./data.csv
echo 'print("hi")' | kumoba write-file "$id" --path /workspace/hi.py
kumoba list-files "$id" --path /workspace
kumoba read-file "$id" --path /workspace/out.png -o out.png
```

`content=@file` reads a local file. Without it, `write-file` reads stdin. Missing parent directories are created as `--user`, or as root without it, so `--path /workspace/src/app/main.py` works without a `mkdir` first. With `--user`, the file commands have the permissions `exec --user` has, supplementary groups included. [Files](/http-api#files) has the owner, group and mode of created directories and the limits.

## Stop, restart and delete

```sh
kumoba stop "$id"      # the VM shuts down, the disk stays
kumoba start "$id"     # boots again with the same disk
kumoba delete "$id"    # removes the sandbox and its disk
```

A sandbox created with the CLI keeps running until you stop it. Pass `--auto-stop-minutes 15` to stop it after 15 idle minutes (the SDK's default), and `--auto-delete-minutes 60` to have kumobad delete it an hour after it stops. To cancel a deletion timer, pass `--auto-delete-minutes null` to `update`.

On x86_64 Linux, pass `--auto-hibernate-minutes 10` to `create` or `update` to save the guest's memory after ten idle minutes. This overrides auto-stop until you set it to `0`. Open commands, shells, file transfers and previews keep the guest awake. The next command restores it. Auto-delete counts from hibernation and removes both disk and memory if the guest stays stopped.

To hibernate manually without interrupting an open operation, pass `--if-idle-for-ms 0` to `hibernate`. A positive value also requires that many milliseconds of inactivity.

kumobad records each sandbox being created, started, stopped and deleted, with the exact time and why it stopped, and keeps that for 72 hours, also after the sandbox is deleted:

```sh
kumoba events
```

Pass the `nextCursor` it prints as `--cursor` to see only what happened since. A stopped sandbox's `kumoba get` shows `stoppedAtMs`, also after kumobad restarts.

## Pause, hibernate and fork

Hibernation saves running processes, open files and `tmpfs` alongside the disk. A command, shell or file request can restore a manually hibernated guest too. Restoring it uses a running slot.

| Guest and host | What you can do |
| --- | --- |
| Linux on x86_64 Linux with KVM | Pause, hibernate, fork and enable automatic hibernation. [Trusted fleets](/guide/fleet#fork-or-move-with-memory) can move or fork memory between compatible hosts. |
| Linux on arm64 Linux with KVM or Apple silicon with Hypervisor.framework | Pause, hibernate and fork locally with the bundled libraries. Hibernation and fork require a kernel GICv3. On Apple silicon they require macOS 15 or later. |
| [macOS on Apple silicon](/guide/macos#pause-and-hibernate) | Pause and resume. Hibernate on APFS if the VM supports saving, then restore on the same Mac. Forking would duplicate the Mac’s identity and is disabled. |

```sh
kumoba pause "$id"       # freeze the VM; its memory stays in RAM
kumoba resume "$id"      # carry on; any command resumes it too
kumoba hibernate "$id"   # save its memory next to the disk and stop it
kumoba resume "$id"      # restore it, every process where it was
kumoba fork "$id" --count 3   # Linux only, three copies
```

A paused sandbox keeps its running slot and RAM. A hibernated one frees both. For a Linux guest, allow about as much disk space as the guest has written to RAM. **`kumoba stop` discards saved memory.** [Save your work before upgrading](/guide/upgrade).

Kumoba skips zero pages and groups adjacent writes. In a 2 GiB, two-vCPU x86_64 KVM desktop test with Chromium open, median hibernation time fell from [8.41 seconds before batching](https://github.com/Parassharmaa/kumoba/actions/runs/50730087830/job/156541749828) to [3.98 seconds after batching](https://github.com/Parassharmaa/kumoba/actions/runs/50730137926/job/156541907077). Median restore time went from 272 to 232 ms and fork time from 7.37 to 4.06 seconds. Each build ran eight hibernations and restores and two forks. Your timings depend on storage and how much memory the guest has used.

A local fork of a Linux guest pauses the sandbox for a moment, then starts each copy with its own disk. Each child gets fresh entropy. If the original had a machine ID, the agent replaces it in each child. The child does not inherit secrets configured through kumobad.

The bundled ARM kernel has no VMGenID driver. On x86_64 Linux, each restore from hibernation and each fork changes the VM generation ID and signals the guest kernel to reseed its random number generator. Pausing and resuming keeps the same ID.

> [!WARNING]
> A fork copies everything already in process memory, including keys, TLS sessions and the state of random number and UUID generators. Processes can run before the kernel handles the signal. Fork before starting sensitive applications, or stop them before forking and restart them separately in each child. If you keep them running, arrange for them to reseed their generators, rotate keys that must be unique and establish new sessions before using them.

Only x86_64 Linux supports hibernation and fork with host folders. If you use the Rust API to mount host folders, each child shares those folders with the parent and siblings. **Writes to a writable folder affect the host and every copy.** Use read-only mounts for shared inputs and keep private output on the sandbox disk. Stop applications that rely on exclusive access before you fork.

On x86_64 Linux, use an unprivileged worker, the patched libkrun, Landlock ABI 3 or later and a filesystem that records creation times. Set `SandboxConfig.mounts` or call `set_mounts` while stopped. Choose separate canonical host directories outside the runtime store and targets below `/workspace`. The HTTP API does not accept host paths.

Keep the original folders and files in place. A restore reopens guest-held files by identity and preserves their offsets. It does not roll back host edits. If a file is missing, replaced or inaccessible, put the original back, check its permissions and retry the restore. To abandon the saved memory, stop the sandbox before changing mounts. Close deleted files before hibernating or forking. Nested mounts, hard-linked files, special files and extended attributes are unsupported.

A pause keeps connections open unless a peer times out. After a restore, or in a forked child, listening sockets survive but clients must reconnect. The parent keeps its connections. Check the outcome of interrupted commands and transfers before trying again. Close any live views before hibernating if you want the sandbox to stay asleep. A reconnect through a preview link can wake it. [Pause, hibernate and fork](/http-api#pause-hibernate-and-fork) has the details.

To keep running processes during a move, use a [fleet memory transfer](/guide/fleet#fork-or-move-with-memory). To move only the disk and settings, stop the sandbox, export it on the source and import it on the destination.

```sh
kumoba export "$id" -o sandbox.kumoba
KUMOBA_URL=https://other-host:7788 kumoba import content=@sandbox.kumoba
```

The archive holds the disk, labels and settings; the new sandbox arrives stopped with a new id. Under a [fleet](/guide/fleet#move-sandboxes-between-hosts), `kumobad fleet move` does both steps and deletes the original.

To delete every sandbox:

```sh
for id in $(kumoba list -q); do kumoba delete "$id"; done
```
