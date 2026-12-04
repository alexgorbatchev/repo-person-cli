---
created_on: 2026-10-29 12:51
last_modified: 2026-11-30 18:00
status: current
---

# repo-person-cli

Synchronize repositories and finish quiet changes with bounded agent assistance. The implementation is one Rust package; the last Go revision is on the `go-legacy` branch.

## Commands
- **Prepare Dependencies:** `just setup`
- **Build Local Binary:** `just build` (compiles to `bin/repo-person`)
- **Run CLI with Arguments:** `just run [args...]`
- **Run CLI in Agent Mode:** `just run-ai [args...]` (`AGENT=1`)
- **Run Tests:** `just test`
- **Run All Checks:** `just check` (formatting, strict Clippy, tests, and at least 90% line and function coverage)
- **Run Linter / Static Analysis:** `just vet` or `just lint`
- **Format Source Code:** `just fmt`
- **Compare with Go:** build the Go binary from `go-legacy` with `go build -ldflags "-X main.version=<package version>" ./cmd/repo-person`, then run `REPO_PERSON_GO=<binary> cargo test --test parity`. Without the variable those tests do nothing.

## Setup & Environment
- **Prerequisites:** Rust (see `rust-version` in `Cargo.toml`), `just`, Git; tests also use `perl`, `ps` and, on Linux, a C compiler.
- **Temporary Files:** Task-owned scratch uses `.tmp/` within the project root. Test fixtures own directories under the system temporary directory. Runtime maintenance state follows the configured XDG location.
- **CI and Releases:** `.github/workflows/ci.yml` runs `just check` on Linux and macOS. `.github/workflows/release.yml` publishes on `v*` tags through `scripts/publish-release.sh`, and re-running it finishes an incomplete release; dispatching it builds and packages without publishing.

## Architecture
- `src/cli.rs`: Clap tree, argument diagnostics, dispatch, exit status.
- `src/context.rs`: captured environment, cancellation and deadlines. Pass the environment through `Context`; never read process variables elsewhere.
- `src/process.rs`: child processes in their own groups, with bounded termination and output.
- `src/git.rs`: bounded Git commands, checkout eligibility, change fingerprints.
- `src/sync.rs`, `src/run.rs`, `src/attempt.rs`: synchronization, the cycle, and one agent attempt.
- `src/config.rs`, `src/state.rs`, `src/registry.rs`, `src/output.rs`, `src/files.rs`: configuration, persisted state, registration, reports, and private files.
- `prompts/`: the bundled agent prompt and result schema, compiled into the binary.

## Conventions
- **Output Formatting & No Decorative Headers:** All CLI output must be plain text without emojis across all modes.
- **Help Screens & Terminal Width:** Help comes from `cli-command-kit`: an aligned hierarchical tree with `├─` and `╰─` glyphs, with long help text wrapped to the terminal width and never truncated.
- **Agent Mode (`AGENT=1`):** When `AGENT=1` is set, output compact key-value pairs or bullets.
- **Hermetic Tests:** Tests run offline against disposable repositories with local bare remotes, stub agents first on `PATH`, and a scratch home. They never start a real agent or touch a real repository.
- **Argument Diagnostics:** Invalid arguments exit 1 with one-line messages such as `unknown command "x" for "repo-person"`. Keep their text stable.

## Safety contracts
- Never force-push, stash, amend, or discard work. Leave dirty, staged, detached, and busy checkouts alone.
- Run every child in its own process group. Cancellation sends SIGTERM to the group and SIGKILL one second later; the group is killed on every return, before its leader is reaped.
- Start every thread that supervises a child before the child, and never with a spawn that panics.
- Write `incomplete.json` before launching the agent, and remove it only after an attempt that was not forced to end. Write `blocked-head` for commits that fail validation.
- Keep the final synchronization and the records of an attempt independent of cancellation, within their own time limits.
- Keep lock paths and `flock` semantics, the state JSON, and the fingerprint encoding stable: other versions may run on the same machine, and a changed fingerprint discards failure cooldowns.
- Test termination and interruption with real subprocesses that trap signals.

## Agent Skill

- `repo-person skill` prints the installation command and URL for `skills/repo-person/SKILL.md`; keep one canonical skill and do not embed it.
- Every agent-mode help screen starts with an alert to read `AGENT=1 repo-person skill` first.
- Keep the skill in sync in the same change whenever public commands, arguments, flags, shorthands, types, defaults, accepted values, environment variables, outputs, errors, or side effects change. Include generated help and completion commands.
- Verify against the implementation and pinned dependencies, update `last_modified`, and run `just check`. Maintain `the_skill_documents_the_whole_interface` coverage of the live command tree.
- Write affirmative usage instructions and factual contracts in the skill. Keep development instructions and negative prohibitions in this file.
- Do not use the usage skill for developing the implementation, invent unsupported operations, read repository files at runtime to print the skill, or maintain a second copy of its text.

## Boundaries
- **Always:** Maintain at least 90% line and function coverage.
- Select checks by affected inputs under the `programming` skill. Run the aggregate `just check` when its full scope applies or an existing protected gate requires it.
- **Never:** Commit compiled binaries (e.g. `bin/repo-person`) to git.
