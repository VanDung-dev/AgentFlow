# Managed sessions

Use this workflow only with authorization for provider inference and the source context it can access. Native host subagents remain a separate option.

## Prepare

1. Inspect configuration and run `agentflow provider --verify-sandbox --json` for Codex. This checks local capabilities without inference. Configure `[providers] codex_auth_file` with an explicit private absolute path outside the repository and worktrees. Never print or copy credentials.
2. Check the configured provider, resource limits and repair policy. `[agents] max_workers` limits admissions. `adaptive_concurrency` can adjust admissions to available resources. Repair requires `repair_enabled` and respects configured attempt and validation limits. Keep changes to policy within the user's authorization.
3. Create a worktree session and write a task plan. Replace the image placeholder with a real, preloaded full image ID. Scripts must exist in the committed source. For example

```toml
protected_paths = ["ci", "tests"]

[validation]
base_image = "sha256:<full-64-character-local-image-id>"
build_script = "ci/build.sh"
test_script = "ci/test.sh"

[inference_budget]
mode = "best_effort"
max_repair_attempts = 1

[[tasks]]
id = "parser"
worker = "worker-01"
description = "Handle the documented parser edge case."
acceptance = ["The parser handles the specified input."]
scope = ["src/parser.rs"]
priority = 50
```

The plan always needs its own `[validation]` table; the defaults in `.agentflow.toml` do not apply here. Each task needs a distinct provisioned worker. Use `depends_on` for ordering and `requires_source` for dependencies whose commits must already be in the worker's ancestry. Overlapping scopes require dependency ordering. Keep validation scripts and protected paths outside task scopes. Plans are immutable once bound to a session.

## Run and observe

```sh
agentflow orchestrate --manifest <manifest> --plan <plan.toml> --allow-remote-inference --wait --json
agentflow session wait --id <session-id> --until action-required --json
agentflow session report --id <session-id> --json
```

The foreground supervisor must remain alive for work to advance. Use the session ID returned by orchestration. A successful wait means the requested condition was reached, even if the session failed. Inspect the report for the outcome. A timeout leaves the supervisor running. Use `session watch --id <session-id> --after <cursor> --follow --jsonl` for event delivery and retain the last committed cursor. Avoid inference calls for status.

`session concurrency --id <session-id> --max-workers 0` pauses new admissions while active turns may finish. Restore an authorized ceiling to resume admissions. Cancellation with `session cancel --id <session-id> --task <task-id>` requests cancellation of that task. It does not pause a container.

## Budgets and repair

Budget fields include `max_total_tokens`, `max_output_tokens`, `deadline_unix_seconds` and `max_repair_attempts`. A task may also specify `[tasks.inference_budget]`. Strict mode requires verifiable enforcement of configured caps and may reject unsupported providers. Best effort accounting is not a guaranteed cap. Usage can be unavailable and provider subscription quotas cannot be inferred from token accounting.

Use validation evidence to identify the failure before repairing. Keep repairs inside the original scope and configured limits. Resource pressure, cancellation and environment failures require their own resolution. For a replacement session bound to a Goal, use `--supersedes <terminal-session-id>` with `--goal <goal-id>` and a new plan and manifest as appropriate. Preserve earlier evidence.
