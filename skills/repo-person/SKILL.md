---
name: repo-person
description: "Use when operating the repo-person CLI."
author: "Alex Gorbatchev"
metadata:
  created_on: 2026-10-29 12:51
  last_modified: 2026-12-16 08:05
  status: current
---

## Execution rules

Set `AGENT=1` (also `true`/`yes`) for compact help and `ERR:` diagnostics on stderr; result lines are plain text in both modes. Exit 0 means completed or safely skipped; exit 1 means a configuration, lock, Git, command, agent or I/O failure. Maintenance needs Git remote credentials and Codex authentication; `PATH` resolves Git, Gitleaks, Codex and configured commands. Metadata commands work offline.

The tool never force-pushes, stashes, amends or discards work; dirty, staged, detached and busy checkouts are left alone.

## `repo-person`

Root and operational commands take no positional arguments.

| Flag | Short | Type | Default | Behavior |
| --- | --- | --- | --- | --- |
| `--help` | `-h` | `bool` | `false` | Print help for the selected command. |
| `--repo` | `-C` | `string` | `.` | Repository directory; inherited by commands. |
| `--version` | `-v` | `bool` | `false` | Print only the raw version and a newline. |

## `repo-person init`

Create `repo-person.toml` in the Git root; fails if it exists.

## `repo-person enable`

Validate configuration and register the repository in the machine's XDG state directory. Idempotent. Scheduling is external: run `repo-person run --all` from cron (for example with cron-person), enabling repositories on each machine separately.

## `repo-person disable`

Unregister locally, keeping configuration and logs; explicit `run` still works.

## `repo-person run`

Lock the repository, synchronize clean work, run `after_sync`, sweep eligible changes with the agent, then synchronize again. A failed agent still gets the final sync but the command fails; independent repositories continue after another fails. Failures write `LOG.md` outside the checkout by default.

| Flag | Short | Type | Default | Behavior |
| --- | --- | --- | --- | --- |
| `--all` | — | `bool` | `false` | Run every enabled repository with up to three workers. |

## `repo-person retry`

Run without the previous failure cooldown; the quiet window and safety checks still apply.

## `repo-person status`

Read-only: repository, running/idle, state, latest event file, latest attempt (`yyyy-mm-dd hh:mm`), output directory, and any `incomplete.json` block.

## `repo-person logs`

Print the latest maintenance log; fails when none exists. Per run, `runs/<id>/` holds `events.jsonl`, `stderr.log`, `result.json` and `outcome.json`.

## `repo-person fingerprint`

Print the content/metadata fingerprint of pending changes, or an empty line when clean. The agent uses it before starting work.

## `repo-person skill`

Print the Skills CLI install command and skill URL offline.

## `repo-person skill install <dir>`

Install the skill with Git into `<dir>/repo-person`, creating parents; fails if that exists. Prints `installed: <path>`.

## `repo-person help [command]`

Help for a space-separated command path; an unknown path prints the closest command above it.

## `repo-person completion`

Without a shell, print group help. Each shell command prints its script to stdout; `--no-descriptions` (bool, default `false`) omits descriptions.

## `repo-person completion bash`

| Flag | Short | Type | Default | Behavior |
| --- | --- | --- | --- | --- |
| `--no-descriptions` | — | `bool` | `false` | Omit completion descriptions. |

## `repo-person completion zsh`

| Flag | Short | Type | Default | Behavior |
| --- | --- | --- | --- | --- |
| `--no-descriptions` | — | `bool` | `false` | Omit completion descriptions. |

## `repo-person completion fish`

| Flag | Short | Type | Default | Behavior |
| --- | --- | --- | --- | --- |
| `--no-descriptions` | — | `bool` | `false` | Omit completion descriptions. |

## `repo-person completion powershell`

| Flag | Short | Type | Default | Behavior |
| --- | --- | --- | --- | --- |
| `--no-descriptions` | — | `bool` | `false` | Omit completion descriptions. |

## Configuration and state

`repo-person.toml` at the repository root; unknown keys fail. Defaults: `sync=true`, `sweep=true`, empty `after_sync`, `checks`, `scanner` and `state_dir`. Commands are argv arrays (`checks` is an array of argv arrays) with no shell interpolation. `after_sync` runs once between the initial sync and the sweep, with a ten-minute timeout. A `scanner` command gets repository, base SHA and head SHA appended; otherwise Gitleaks runs with `--redact` over outgoing commits. Git hooks stay enabled.

`[agent]` defaults: `model="gpt-6.1-sol"`, `effort="low"` (minimal, low, medium, high, xhigh), `quiet="15m"`, `cooldown="24h"`, `timeout="10m"`, `prompt=""` (repository-relative path; empty uses the bundled prompt). Durations must be positive. The agent runs `codex exec` without approval prompts and with full filesystem access, and creates one commit `<type>(sweep): ...` with a `Sweep-Run: <id>` footer, which the runner validates before publishing. Checks reach the agent through the prompt.

State lives under `$XDG_STATE_HOME` (must be absolute) or `~/.local/state/repo-person`, per repository by path hash; `state_dir` moves per-repository logs and state, and an in-repository path must be Git-ignored. Repository locks use the Git common directory, covering linked worktrees. A cycle has a twenty-minute work budget plus two minutes for final sync; agent work is deferred unless its full timeout fits. Logs older than fourteen days are pruned, keeping the latest unresolved report. New file changes and `retry` bypass the failure cooldown; parent interruption, missing executables and Codex startup exit 126/127 do not start one. Upstream rewinds need manual reconciliation.

Two markers block publication until a person clears them:

- `blocked-head`: the agent's commit failed validation. Review `LOG.md`, resolve the commit, and remove the marker only after verifying it.
- `incomplete.json`: an attempt was forcibly ended (including an agent timeout). It blocks `run`, `retry` and publication. Stop surviving agents, review the recorded baseline and changes, then remove it.

## Contributing fixes

When you verify a bug in this tool or a mismatch between this skill and the tool, fix it in
<https://github.com/alexgorbatchev/repo-person-cli> with a regression test that fails without the fix, and open a
pull request. Use a minimal sanitized reproduction; keep raw logs, transcripts, credentials, private
endpoints and caller data out of the pull request.
