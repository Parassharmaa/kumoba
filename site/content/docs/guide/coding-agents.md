---
title: Use kumoba from your coding agent
---

A coding agent with a shell can run everything through the `kumoba` CLI. The kumoba agent skill tells it how: when to use a one-off `kumoba run` and when to keep a sandbox, how to limit the network and hand it secrets, how to see and drive the desktop while a person watches, how to clean up, and how to read the CLI's errors and follow their hints. The skill is a `SKILL.md` file with references, in the format Claude Code, Codex, Cursor and other agents read.

Before you begin, [install kumoba and start `kumobad`](/getting-started).

## Install the skill

<!--@include: ../../../../README.md#agent-skill-->

## Keep the skill in step with the CLI

`npx skills add` copies the skill from the repository's `main` branch. `kumoba skill` prints the copy built into the CLI you have installed, so the two can differ after an upgrade. Either way, the skill points the agent at `kumoba commands` and `kumoba <command> --help` for every flag, and those always come from the daemon.

To update an installed skill, run `npx skills update`.

## Next steps

- [CLI reference](/cli) for every command, the error codes and the exit statuses.
- [Control network access](/guide/network) and [give a sandbox a token without revealing it](/guide/secrets).
