# Goals

Use a Goal when acceptance criteria and evidence should persist across sessions. Create it from the intended project directory.

```sh
agentflow goal create --objective "Implement the requested change" \
  --acceptance "The requested behavior is verified" \
  --acceptance "Required regression checks pass" --json
agentflow goal status --id <goal-id> --json
agentflow goal budget --id <goal-id> --json
```

For managed work, bind the session with `orchestrate --goal <goal-id>` and the required manifest, plan and inference authorization flags. Use `goal report --id <goal-id> --json` to inspect sessions, evidence and proposals. Budget limits can be supplied at creation with `--max-total-tokens`, `--max-output-tokens`, `--max-repair-attempts` and `--budget-mode`. A goal deadline can be set with `--deadline-unix-seconds`.

Complete only after checking the current verified proposals and confirming every acceptance criterion. Repeat `--accept` for each confirmed one-based criterion number.

```sh
agentflow goal complete --id <goal-id> --accept 1 --accept 2 --json
```

Completion records the Goal outcome. Applying a proposal or pushing a branch remains a separate authorized action.
