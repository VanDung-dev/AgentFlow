# AgentFlow

**Let several coding agents work on one repository at once, and merge only what has been tested.**

AgentFlow is a command-line tool and an agent skill. It works with any coding agent that can run shell commands, including Claude Code, Codex, Cursor, Gemini CLI, GitHub Copilot and OpenCode. Your agent still plans, delegates and decides. AgentFlow supplies what parallel agents usually lack:

| Problem | What AgentFlow does |
|---|---|
| Agents overwrite each other's edits | Gives each worker its own Git worktree and branch |
| An agent says "tests pass" and you have to trust it | Builds and tests the exact commit in an isolated Docker container |
| Nobody remembers which commit was tested | Keeps the commit, exit codes, limits and logs as evidence |
| Untested work slips into `main` | An optional Git hook refuses worker commits without passing evidence |
| Several agents overload the machine | Checks CPU, memory and disk first, and defers work when they are short |

## How it works

1. `agentflow worktree create` makes one worktree per task.
2. Your agent gives each worktree to a subagent, which commits its work there.
3. `agentflow run` builds and tests each commit in Docker and records the result.
4. Someone other than the author reviews each commit.
5. The commits are combined in a new worktree, and the combination is tested too.
6. The tested result is fast-forwarded into your branch.

The [AgentFlow skill](skills/agentflow/SKILL.md) teaches an agent these steps.

### What it does not do

- It does not start or manage your agent's own subagents.
- It runs only the tests your project has. If an agent misses a bug and writes no test for it, the run still passes, so keep the review step.
- It is not needed for one small change in one checkout.

## Install

You need macOS or Linux, Git, [Rust](https://rustup.rs) 1.96 or newer and a C compiler. Validation also needs Docker Engine, Docker Desktop or OrbStack on the same machine.

### Ask your agent to do it

Paste this into any coding agent:

```text
Install AgentFlow by following the "Install by hand" section of
https://github.com/VanDung-dev/AgentFlow/blob/main/README.md

- Install the CLI and the skill from the same checkout.
- Put the skill in the user skills directory that you read. If you do not support skills, use the AGENTS.md fallback in that section.
- If an agentflow skill is already installed, show me what differs and ask before replacing it.
- Ask before installing Rust or Docker, starting Docker or pulling an image.
- Finish with the "Check the installation" commands. Report the commit you installed, the skill location and whether Docker is ready.
```

### Install by hand

**1. Install the CLI.** Keep the checkout, because the skill comes from it too.

```sh
git clone https://github.com/VanDung-dev/AgentFlow agentflow-src
cargo install --locked --path agentflow-src/crates/cli
```

Cargo installs to `~/.cargo/bin`, which must be on your `PATH`. Release v0.2.0 lacks commands that the current skill uses, so install from `main` until a newer release is available.

**2. Install the skill.** Copy the whole `skills/agentflow` directory to the place your agent reads:

| Agent | For you, in every project | For one project |
|---|---|---|
| Claude Code | `~/.claude/skills/` | `.claude/skills/` |
| Codex, Cursor, Gemini CLI, GitHub Copilot, OpenCode, Windsurf, Cline, Amp | `~/.agents/skills/` | `.agents/skills/` |
| Another agent with [Agent Skills](https://agentskills.io) support | See its documentation | Often `.agents/skills/` |

```sh
# Claude Code
mkdir -p ~/.claude/skills
cp -R agentflow-src/skills/agentflow ~/.claude/skills/

# Codex, Cursor, Gemini CLI, GitHub Copilot, OpenCode and others
mkdir -p ~/.agents/skills
cp -R agentflow-src/skills/agentflow ~/.agents/skills/
```

**No skill support?** Copy the directory anywhere the agent can read, then add this line to the instructions file it loads, such as `AGENTS.md`:

```text
When splitting code changes between agents, or checking an agent's commit, read and follow /absolute/path/to/skills/agentflow/SKILL.md.
```

**3. Check the installation.** Start a new agent session so that it finds the skill.

```sh
agentflow guard --help
agentflow doctor --json
```

`guard --help` fails if the CLI is too old for the skill. In the `doctor` output, Docker is ready when `docker.engine_version.status` and `docker.capacity.status` are `available`.

### Update or remove

To update, run `git pull` in `agentflow-src`, repeat the `cargo install` command, then delete the old skill directory and copy the new one. Update both together.

To remove AgentFlow, run `cargo uninstall agentflow` and delete the skill directory. In a project that used it, delete `.git/hooks/reference-transaction` if you installed the guard. `.agentflow/` holds that project's worktrees and evidence. Delete it only when you need neither, then run `git worktree prune`.

## Set up a project

Validation needs a Docker image that is already on your machine and two scripts that are committed to the repository. Find the image's full ID:

```sh
docker image inspect --format '{{.Id}}' python:3.12-alpine
```

Then create `.agentflow.toml` in the root of the repository:

```toml
[validation]
base_image = "sha256:<full image ID>"
build_script = "ci/build.sh"
test_script = "ci/test.sh"
```

Commit it, or add it to `.git/info/exclude` to keep it local.

The scripts run with `/bin/sh` from the repository root, without network access, so the image must already contain your dependencies. The source tree is read-only during the test, and `/tmp` offers 32 MB. The default limits are 1 CPU, 512 MB of memory, 128 processes and 10 minutes. Change them under `[execution]`:

```toml
[execution]
cpu_millis = 2000
memory_mib = 2048
timeout_seconds = 1200
test_filesystem = "writable"
```

Now ask your agent for the work, for example:

> Use AgentFlow. Split these three features between three subagents, review each one, and merge them when everything passes.

## Commands

Run every command from the same directory, normally the repository root. Add `--json` for machine-readable output.

| Command | Purpose |
|---|---|
| `agentflow doctor` | Show Git, Docker and machine readiness |
| `agentflow worktree create --count 3` | Create one worktree and branch per worker |
| `agentflow run --manifest <path> --worker worker-01` | Build and test that worker's commit |
| `agentflow evidence show --run <id>` | Show a run's result and where its logs are |
| `agentflow evidence verify --revision <commit>` | Succeed only if that exact commit passed, no test script still fails on it, and its evidence is intact |
| `agentflow guard install` | Install the merge check |
| `agentflow status` | Show reservations and the last resource sample |
| `agentflow recover`, `agentflow gc --run <id>` | Preview cleanup; add `--apply` to do it |

`worktree create` prints the manifest path. `run` exits with 75 when the machine is too busy to start; `--wait-seconds 300` makes it keep trying.

### The merge guard

`agentflow guard install` adds a `reference-transaction` Git hook. It runs `evidence verify` whenever a worker commit would enter another local branch, including by fast-forward. An existing hook with that name is left alone and reported as an error. The hook stores absolute paths, so install it again after moving the project or the `agentflow` executable.

The guard prevents accidents and is not a security boundary. Squash merges, cherry-picks and `core.hooksPath` overrides bypass it. It checks worker commits, so test the combined result in a worktree of its own.

## Advanced use

- **[Signed quality gates and recovery](skills/agentflow/references/quality-recovery.md):** named reviewers and approvers sign their decisions with SSH keys, and `agentflow integrate` applies only approved candidates. It fast-forwards a clean local branch and never pushes. Git filters are disabled, so run `git lfs pull` afterwards if you use Git LFS.
- **[Managed provider sessions](skills/agentflow/references/managed-sessions.md):** AgentFlow calls Codex, Anthropic or Ollama itself. This sends source code to the provider and requires `--allow-remote-inference`.
- **[Goals](skills/agentflow/references/goals.md):** acceptance criteria and evidence that last across sessions.

## State and privacy

State lives in `.agentflow/` in the directory where you run the command, and AgentFlow excludes it from Git. It holds the registry, worktrees and logs. Logs contain whatever your scripts print, so keep the directory private.

AgentFlow defers work when the machine is short of resources, and the error names the resource. The `[storage]` percentage limits apply only when free space is also below twice `minimum_free_space_gb`, which is 20 GB by default.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

Tests that use Docker or the installed Codex sandbox are opt-in. Docker tests need a local Engine and `AGENTFLOW_LIVE_BASE` set to the ID of a Linux image on your machine.

## License

[MIT License](LICENSE)
