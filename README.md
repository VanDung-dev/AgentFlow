# AgentFlow

AgentFlow gives coding agents tools for managing Git worktrees, validating committed changes in Docker, and retrieving durable evidence. Codex can use these tools alongside its native subagents. The agent owns task planning and decisions about delegation and integration.

## Install

### Manual installation

Requires Git, Rust 1.96+, a C compiler and Docker for validation.

```sh
cargo install --git https://github.com/VanDung-dev/AgentFlow --tag v0.1.0 --locked agentflow

git clone --depth 1 --branch v0.1.0 https://github.com/VanDung-dev/AgentFlow agentflow-src
mkdir -p ~/.agents/skills
cp -R agentflow-src/skills/agentflow ~/.agents/skills/

agentflow doctor --json
```

The copy installs the Codex skill and its references. Check for an existing skill before copying. Ensure `~/.cargo/bin` is on PATH.

### Prompt agent

```text
Install AgentFlow and its skill from https://github.com/VanDung-dev/AgentFlow.
Select an existing stable tag, install the CLI with Cargo, and copy the complete skills/agentflow directory from the same tag to your user skills directory.
Preserve existing local changes. Run agentflow doctor --json and inspect the docker.engine_version and docker.capacity observations. If available, check for a suitable preloaded Linux image.
Ask before starting Docker/OrbStack or pulling images. Report the tag, skill location and Docker readiness.
```

From a local checkout, the CLI can also be installed with `cargo install --locked --path crates/cli`.

## Work with coding agents

```sh
agentflow init --json
agentflow worktree create --count 3 --json
agentflow status --json
```

The worktree command returns a session manifest, branch names and paths. Assign each native subagent a separate worktree and a bounded task. Have workers commit their changes when the workflow authorizes commits. Keep the manifest path for validation.

Use a trusted, preloaded Linux Docker image with `/bin/sh` and the dependencies needed by the project. Supply its full immutable image ID. Commit the build and test scripts along with the worker revision.

```sh
agentflow run --manifest /path/to/session.json --worker worker-01 \
  --base-image sha256:<full-image-id> --build-script ci/build.sh \
  --test-script ci/test.sh --json
agentflow evidence show --run <run-id> --json
```

AgentFlow records the source revision, exit codes, limits, cleanup and evidence references. Build and test run in managed containers. A failed or deferred run needs investigation before integration. Native subagent lifecycle controls remain with the host agent.

## State and resources

Project state lives in `.agentflow/` under the invocation directory. Use the same directory for subsequent commands. The directory contains the registry, worktrees and retained evidence. Keep it private and exclude it from version control.

`doctor --json` reports local capabilities. `status --json` reports reservations and the last resource sample, including its age. Configurable CPU, memory, PID, storage and network limits govern managed workloads. AgentFlow may defer work under resource pressure.

```sh
agentflow recover --json
agentflow gc --run <run-id> --json
```

Recovery and garbage collection support explicit apply operations. Inspect the preview before using `--apply`.

## Quality and integration

With a trusted quality policy configured, initialize the session's quality checks and run them against each committed worker revision.

```sh
agentflow --config /path/to/policy.toml quality --manifest /path/to/session.json init --json
agentflow --config /path/to/policy.toml quality --manifest /path/to/session.json check --subject worker-01 --json
agentflow --config /path/to/policy.toml quality --manifest /path/to/session.json status --subject worker-01 --json
```

Worker review and final approval use enrolled SSH signing keys. `integrate prepare` creates an integration candidate from eligible workers. Verify the candidate and record the required decisions before requesting a proposal. Applying the proposal to a target branch remains a separate action.

## Optional managed provider sessions

AgentFlow also supports scoped proposal turns through Codex, Anthropic Messages and Ollama. This workflow requires an explicit task plan and `--allow-remote-inference` authorization. Codex dispatch requires a private, explicitly configured authentication file and a verified sandbox. Provider capabilities and budget enforcement vary.

```sh
agentflow provider --verify-sandbox --json
agentflow orchestrate --manifest /path/to/session.json --plan tasks.toml --allow-remote-inference --wait --json
agentflow session report --id <session-id> --json
```

Use `session wait` or `session watch` for durable events. `session concurrency --max-workers 0` pauses new provider admissions while active turns drain. Subscription quotas are currently unavailable. Strict total-token and Codex token caps are unsupported; consult provider capabilities before setting budgets.

The [AgentFlow skill](skills/agentflow/SKILL.md) guides coding agents through worktrees, validation, evidence and integration.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

Docker integration tests and the installed Codex sandbox probe are opt-in. Docker tests require a local Engine and `AGENTFLOW_LIVE_BASE` set to a preloaded Linux image ID.

## License

[MIT License](LICENSE)
