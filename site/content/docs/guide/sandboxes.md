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

Hibernation saves running processes, open files and `tmpfs` alongside the disk. A command, shell or file request can restore a manually hibernated guest, which consumes a running slot.

| Guest and host | What you can do |
| --- | --- |
| Linux on x86_64 Linux with KVM | Pause, hibernate, fork and enable automatic hibernation. [Trusted fleets](/guide/fleet#fork-or-move-with-memory) can move or fork memory between compatible hosts. |
| Linux on arm64 Linux with KVM or Apple silicon with Hypervisor.framework | Pause, hibernate and fork locally with the bundled libraries. Hibernation and fork require a kernel GICv3 (macOS 15 or later on Apple silicon). |
| [macOS on Apple silicon](/guide/macos#pause-and-hibernate) | Pause and resume. Hibernate on APFS if the VM supports saving, then restore on the same Mac. Forking is disabled because it would duplicate the Mac's identity. |

```sh
kumoba pause "$id"       # freeze the VM; its memory stays in RAM
kumoba resume "$id"      # carry on; any command resumes it too
kumoba hibernate "$id"   # save its memory next to the disk and stop it
kumoba resume "$id"      # restore it, every process where it was
kumoba fork "$id" --count 3   # Linux only, three copies
```

- A paused sandbox keeps its running slot and RAM; a hibernated sandbox frees both.
- For a Linux guest, reserve roughly as much free disk space as the guest has written to RAM.
- **`kumoba stop` discards saved memory.** [Save your work before upgrading](/guide/upgrade).
- Hibernation skips zero pages and batches adjacent writes. On a 2 GiB, 2-vCPU x86_64 KVM desktop with Chromium open, median timings are ~4.0 s to hibernate, ~232 ms to restore, and ~4.1 s to fork (results vary by storage and active memory).

### Fork behavior and security

A local fork pauses the parent briefly and starts each child with its own disk, fresh entropy, and (when present) a replaced machine ID. Children do not inherit secrets configured through kumobad.

On x86_64 Linux, every restore and fork rotates the VM generation ID so the guest kernel reseeds its RNG (the bundled ARM kernel has no VMGenID driver). Pausing and resuming keeps the same ID.

> [!WARNING]
> A fork copies everything already in process memory, including keys, TLS sessions, and RNG/UUID generator state, and processes can run before the kernel processes the VMGenID signal. Fork before starting sensitive applications, or stop them before forking and restart them per child.

### Host folders and mounts

Only x86_64 Linux supports hibernation and fork with host folders (requires an unprivileged worker, Landlock ABI 3+, and a filesystem with creation times). Configure `SandboxConfig.mounts` or call `set_mounts` while stopped using canonical host paths outside the runtime store and targets under `/workspace` (the HTTP API does not accept host paths).

- **Shared writes.** Forked children share mounted host folders with the parent and siblings, so **writes to a writable folder affect the host and every copy**. Use read-only mounts for shared inputs and stop exclusive-access apps before forking.
- **Restore requirements.** Keep mounted folders and files in place; restore reopens guest-held files by identity and preserves offsets without rolling back host edits. Close deleted files before hibernating or forking, and stop the sandbox before changing mounts if you want to discard saved memory. Nested mounts, hard-linked files, special files, and extended attributes are unsupported.

### Connections and export

- **Connections.** A pause keeps connections open unless a peer times out. After a restore or fork, listening sockets survive, but clients must reconnect (the parent keeps its connections). Close live views before hibernating because a preview reconnect can wake the guest. See [Pause, hibernate and fork](/http-api#pause-hibernate-and-fork).
- **Moving between hosts.** For live memory moves, use a [fleet memory transfer](/guide/fleet#fork-or-move-with-memory). To move only the disk and settings, stop the sandbox, export it, and import it on the destination:

```sh
kumoba export "$id" -o sandbox.kumoba
KUMOBA_URL=https://other-host:7788 kumoba import content=@sandbox.kumoba
```

The archive contains the disk, labels, and settings; the imported sandbox starts stopped with a new ID. Under a [fleet](/guide/fleet#move-sandboxes-between-hosts), `kumobad fleet move` handles export, import, and cleanup in one step.

## Persistent checkpoints and fast resets

When many tasks or evaluation episodes share the same warmed-up state (installed dependencies, loaded caches, running services), capture a **checkpoint** instead of booting from scratch or keeping a parent VM alive:

```sh
# 1. Warm up a sandbox and capture an immutable checkpoint (memory + CoW disk)
id=$(kumoba create --image default --start -q)
kumoba exec "$id" -- pip install pytest numpy
ckpt=$(kumoba checkpoint create --sandbox-id "$id" --name py-warm -q)
kumoba delete "$id"   # the checkpoint stands on its own and uses zero running slots

# 2. Boot any number of isolated sandboxes from the checkpoint
s1=$(kumoba create --checkpoint "$ckpt" --start -q)
s2=$(kumoba create --checkpoint "$ckpt" --start -q)

# 3. Reset a sandbox in place between episodes without losing its slot or secrets
kumoba reset "$s1"
```

- **Zero idle overhead.** A checkpoint lives read-only (`0400`) on disk and consumes zero running slots and zero live VM RAM while idle.
- **Copy-on-write isolation.** Every sandbox booted or reset from a checkpoint gets a fresh writable `root.qcow2` layer over the checkpoint's read-only disk and maps `memory.img` with `MAP_PRIVATE`, plus a rotated VMGenID, fresh guest entropy and updated clock. Writes in one sandbox never mutate the checkpoint or leak to siblings.
- **Slot-preserving reset.** `kumoba reset` stops the worker while holding the sandbox's running slot, resets the disk layer, clears stale desktop observation state IDs, and restores the checkpoint immediately—keeping the sandbox ID, labels, network policy, egress routes and attached secrets intact.
- **Safe cleanup and replication.** `kumoba checkpoint delete` refuses while any sandbox still links the checkpoint's backing disk or maps its memory image. Export and import checkpoints (`kumoba checkpoint export` / `KUMOBA_TRANSFER_TOKEN_FILE=... kumoba checkpoint import`) over a Unix socket or mutual TLS to replicate them across compatible x86_64 Linux hosts; `kumobad fleet` automatically routes `--checkpoint` creates to hosts advertising that checkpoint.

To delete every sandbox:

```sh
for id in $(kumoba list -q); do kumoba delete "$id"; done
```
