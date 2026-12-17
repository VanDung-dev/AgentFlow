---
name: agentflow
description: Coordinate a multi-task coding change through the local AgentFlow runtime. Use for task dependency planning, dedicated worker worktrees, managed Codex execution, Docker validation, and reporting integration readiness.
---

# Coordinate AgentFlow work

1. Run `agentflow doctor --json` before planning execution. Check the local Docker Engine, Git checkout, and provider availability. Run `agentflow provider --verify-sandbox --json` before using Codex. Treat missing capabilities and denied probes as blockers for that execution path.
2. Specify acceptance criteria, required validation scripts, and an allowed path scope for each task. Use dependencies to serialize tasks with overlapping scopes or coupled interfaces. A dependency waits for managed validation. Use a source prerequisite when the worker must already contain the prerequisite commit.
3. Provision each worker with `agentflow worktree create`. Keep pending user changes in place and respect the configured dirty checkout policy. Use the manifest and the agreed task plan with `agentflow orchestrate`. Obtain authorization for remote inference before passing its opt-in flag.
4. Read `agentflow session status --id <session-id> --json` for worker state and validation references. Use `agentflow status --json` for reservations and pressure. Respect deferrals and cancellation. Keep builds and tests in the managed Docker path and judge results using recorded exit codes and source revisions.
5. Require an independent reviewer before integration. Follow the configured mandatory gates and request controlled integration only when the runtime supports it and the developer has authorized it. Report validated worker revisions, failed or missing checks, provider limitations, and any integration that remains pending.

The Rust runtime enforces isolation, admission, lifecycle, scope, and cleanup. Use the local AgentFlow documentation for plan schema, provider setup, and current integration capabilities.
