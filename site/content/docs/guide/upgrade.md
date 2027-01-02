---
title: Upgrade or uninstall
description: Upgrade kumoba with the installer while your sandboxes stay, drain a shared host first, install a specific version, or uninstall kumoba completely.
---

## Before stopping the daemon

> [!WARNING]
> **Resume hibernated sandboxes with the current runtime and save work to disk first.** Upgrading from 0.21 to 0.22 changes the Linux memory snapshot format. An older local snapshot can fall back to booting from the existing disk. Unsaved edits, running processes and files in `tmpfs` are then lost. A host with zero running sandboxes can still have saved guests. Persistent checkpoints are also bound to the host worker binary and firmware hashes; after an upgrade that changes `kumoba-worker` or `libkrunfw`, existing checkpoints are refused (`400`) and should be re-captured from a fresh sandbox.

1. Check each sandbox summary for `"hibernated": true`. A hibernated sandbox also reports `"state": "stopped"`.
2. Resume each guest whose memory you need, one at a time if slots are limited. Use the original host and runtime. A strict drain blocks restores.
3. Save the application's work to persistent storage. Back up anything you need to keep outside the sandbox.
4. Stop the guest when you can discard its in-memory state. Check the deletion timer first. If you cannot resume a guest, keep the old runtime available until you recover its work.

## Upgrade

1. Stop kumobad: press Ctrl-C in its terminal, or run `pkill -x kumobad`.
2. Run the installer again:

   ```sh
   curl -fsSL https://kumoba.dev/install.sh | bash
   ```

   The installer replaces the binaries and VM libraries together. It downloads the new default image when the version changes. Existing sandbox disks keep their installed software.
3. Start kumobad again.
4. Update the SDK in your projects with `npm install kumoba@latest`.

Stopping kumobad stops its sandboxes. Under systemd, give the unit `KillMode=mixed` and `TimeoutStopSec=90`, as [Run kumobad as a service](/service) shows, so the guests shut down cleanly. On a host other clients use, run `kumoba drain` first so no new sandboxes arrive, and wait until `kumoba capacity` shows `"running": 0`. A restart ends the drain; start kumobad with `KUMOBAD_DRAIN_ON_START=1` to check the host before `kumoba undrain` puts it back in service.

Read the [changelog](/changelog) first. While kumoba is alpha, a minor version (0.2 to 0.3) may change the API, and a protocol change needs new images.

## Moving from 0.21 to 0.22

The guest protocol stays at v3. Existing v3 images can still boot. For [Chromium controls](/guide/desktop#control-chromium-by-element), use a new sandbox with the updated default image. Its `kumoba-browse` helper uses a separate profile, so you may need to sign in again.

| If you use | What to check |
| --- | --- |
| Manual installation | Keep `kumobad`, `kumoba-worker` and `libkrunfw` from the same release together. [Check the host requirements](/install). |
| Idle or manually hibernated guests | A command, shell or file call can now start a restore and use a slot. Automatic hibernation is off by default. On x86_64 Linux a positive `autoHibernateMinutes` overrides auto-stop. Auto-delete counts from hibernation and removes the disk and saved memory. Set `autoDeleteMinutes` to `null` to clear it. |
| [Fleets](/guide/fleet#fork-or-move-with-memory) | Configure separate transfer credentials and matching builds before moving memory. An ordinary fork stays local. After an upgrade, create a fresh checkpoint on the source before moving it. |
| [TypeScript SDK](/typescript#find-sandboxes-and-read-the-access-log) | Handle `list_truncated` even with a limit. An access-log iterator can return entries and then throw `AccessLogIncompleteError`. Save the cursor with `since` and `until`. Handle the new `reset` outcome for connections interrupted by hibernation. |
| File downloads | Use a writable directory and a writable regular file or a new path. Replace symlink destinations with the intended real path. Failed or cancelled downloads preserve the previous file. |
| [Rust integrations](/rust) | Update direct `WorkerConfig` initializers to include `mount_ids`. For a local fork with writable host folders, parent and child share changes to those folders. |

## Install a specific version

```sh
curl -fsSL https://kumoba.dev/install.sh | KUMOBA_VERSION=@version@ bash
```

## Uninstall

1. Stop kumobad.
2. Remove its directory, which holds the binaries, images, sandboxes and token:

   ```sh
   rm -rf ~/.kumoba
   ```

3. Remove the `~/.kumoba/bin` line from your shell profile.
