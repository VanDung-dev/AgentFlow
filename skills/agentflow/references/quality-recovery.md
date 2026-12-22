# Quality, integration and recovery

## Signed gates

Use a trusted configuration with a quality policy, an immutable image ID, committed check scripts, protected paths, and enrolled independent reviewers and approvers. Reviewers and approvers use distinct Ed25519 keys. Do not modify policy or impersonate a signer to make a gate pass.

```sh
agentflow --config <policy.toml> quality --manifest <manifest> init --json
agentflow --config <policy.toml> quality --manifest <manifest> check --subject <worker-id> --json
agentflow --config <policy.toml> quality --manifest <manifest> status --subject <worker-id> --json
```

For a decision, generate the unsigned statement for the enrolled signer. The actual reviewer or approver reviews the evidence and signs with their private key. Keep private keys outside the repository.

```sh
agentflow --config <policy.toml> quality --manifest <manifest> statement --subject <subject> --signer <principal> --kind review > statement.json
ssh-keygen -Y sign -f <reviewer-private-key> -n agentflow-quality-v1 statement.json
agentflow --config <policy.toml> quality --manifest <manifest> record --statement statement.json --signature statement.json.sig --json
```

Use the namespace `agentflow-quality-v1` for signing. Use `--kind approval` for the final approver, `--reject` for a negative decision, and `--approve-protected-changes` only when the signer explicitly approves those changes. Generate a fresh statement for the current revision and evidence.

## Integration

```sh
agentflow --config <policy.toml> integrate --manifest <manifest> prepare --worker <worker-01> --worker <worker-02> --json
agentflow --config <policy.toml> quality --manifest <manifest> check --subject <candidate-id> --json
agentflow --config <policy.toml> quality --manifest <manifest> status --subject <candidate-id> --json
agentflow --config <policy.toml> integrate --manifest <manifest> proposal --candidate <candidate-id> --json
```

If preparation reports a conflict, resolve it in the returned integration worktree, stage the resolution, then use `integrate --manifest <manifest> resume --candidate <candidate-id>` with the same configuration. Check and obtain the required signed decisions for the candidate before requesting a proposal. If the target moved, prepare a new candidate against the intended target and repeat verification. A proposal does not apply itself to the target branch.

## Recovery

Inspect `agentflow recover --manifest <manifest> --json` and `agentflow gc --run <run-id> --json` for interrupted work and cleanup candidates. Apply recovery or cleanup with `--apply` only when authorized after reviewing the preview. Preserve evidence needed for review. Use `agentflow evidence pin --run <run-id> --json` when retention is required.
