# Quality, integration and recovery

The usual path in the skill needs none of this. Use signed gates when the user requires recorded decisions from named reviewers and approvers. Run every command from the main checkout.

## Signed gates

The user supplies the policy and the public keys. Every reviewer and approver needs a different Ed25519 key. Do not change the policy, create keys for other people or sign for them to make a gate pass.

```toml
[quality]
base_image = "sha256:<full image ID>"
build_script = "ci/build.sh"
unit_script = "ci/test.sh"
protected_paths = ["ci"]

[quality.reviewers.alice]
public_key = "ssh-ed25519 <key>"

[quality.approvers.bob]
public_key = "ssh-ed25519 <key>"
```

`public_key` holds the key type and the key, without the trailing comment. Set `worker = "worker-01"` on a reviewer who wrote that worker's code. `integration_script` and `regression_script` default to `unit_script`, and matching scripts reuse the recorded run for the same revision. `[quality.static_analysis]` and `[quality.security]` each accept `script` and `required`.

Pass `--config <policy.toml>`, or put the policy in `.agentflow.toml` in the main checkout and omit `--config`. The local file is protected from worker changes. All workers must have committed their work.

```sh
agentflow quality --manifest <manifest> init --json
agentflow quality --manifest <manifest> check --subject <worker-id> --json
agentflow quality --manifest <manifest> status --subject <worker-id> --json
```

For a decision, generate the unsigned statement for the enrolled signer. The actual reviewer or approver reviews the evidence and signs with their private key. Keep private keys outside the repository.

```sh
agentflow quality --manifest <manifest> statement --subject <subject> --signer <principal> --kind review > statement.json
ssh-keygen -Y sign -f <reviewer-private-key> -n agentflow-quality-v1 statement.json
agentflow quality --manifest <manifest> record --statement statement.json --signature statement.json.sig --json
```

Use the namespace `agentflow-quality-v1` for signing. Use `--kind approval` for the final approver, `--reject` for a negative decision, and `--approve-protected-changes` only when the signer explicitly approves those changes. Generate a fresh statement for the current revision and evidence.

## Integration

```sh
agentflow integrate --manifest <manifest> prepare --worker <worker-01> --worker <worker-02> --json
agentflow quality --manifest <manifest> check --subject <candidate-id> --json
agentflow quality --manifest <manifest> status --subject <candidate-id> --json
agentflow integrate --manifest <manifest> proposal --candidate <candidate-id> --json
agentflow integrate --manifest <manifest> apply --candidate <candidate-id> --json
```

If preparation reports a conflict, resolve it in the returned integration worktree, stage the resolution, then use `integrate --manifest <manifest> resume --candidate <candidate-id>` with the same configuration. Check and obtain the required signed decisions for the candidate before requesting a proposal. If the target moved, prepare a new candidate against the intended target and repeat verification. A proposal does not apply itself. `integrate apply` re-verifies the current proposal and fast-forwards the clean local target checkout recorded by the candidate; it refuses a moved target, dirty checkout or pending Git operation and never pushes. Use it only when applying is authorized.

## Recovery

Inspect `agentflow recover --manifest <manifest> --json` and `agentflow gc --run <run-id> --json` for interrupted work and cleanup candidates. Apply recovery or cleanup with `--apply` only when authorized after reviewing the preview. Preserve evidence needed for review. Use `agentflow evidence pin --run <run-id> --json` when retention is required.
