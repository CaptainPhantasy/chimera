# CHIMERA in GitHub Actions

Two files:

- `chimera.yml` is a workflow. Copy it to `.github/workflows/` in your project.
- `ci-policy.json` decides what the run may do. Copy it to `.github/workflows/ci-policy.json`, or change the `--policy` path in the workflow.

Set a repository secret `CHIMERA_API_KEY` and the repository variables `CHIMERA_BASE_URL` and `CHIMERA_MODEL` for your model service.

The run uses `chimera run --unattended --policy FILE`. Nobody is asked anything. An action the policy does not allow is refused, and the model is told so it can finish without it. Deny rules always win. The run counts as done only when the completion checks in the policy pass.

| Exit status | Meaning |
| --- | --- |
| 0 | Done, and the completion checks passed. |
| 1 | An error, such as a model service that could not be reached or a policy file that is not valid. |
| 2 | Unfinished: the completion checks still failed after three tries, or the work limit was reached. Work is saved in the record. |

The example policy lets the model edit `src/` and `tests/` and run `cargo test`, `cargo clippy` and `cargo fmt`. Change it for your project. See [the policy file](../../docs/USER_MANUAL.md#the-policy-file), [completion checks](../../docs/USER_MANUAL.md#completion-checks) and [unattended runs](../../docs/USER_MANUAL.md#unattended-runs).

Commands, checks and hooks run inside the Linux sandbox, which has no network. Fetch dependencies in an earlier step, as the example does.

This example has not been run on GitHub's own runners yet. The same steps are tested locally on Linux.
