# Contributing to CHIMERA

Thank you for your interest in contributing. This guide covers the common workflows for developing, testing, and submitting changes.

Development setup
- Install Rust (stable) and Cargo
- Clone repository and build: `cargo build --workspace`
- Run the CLI locally: `cargo run -p chimera-cli -- <command>`

Testing
- Run unit and integration tests: `cargo test --workspace`
- Coverage artifacts are produced under `target/llvm-cov` in CI.

Code style
- Format code with `cargo fmt` (project uses gofumpt for Go; Rust uses `rustfmt` defaults)
- Write clear tests for behavior and edge cases

Making changes
1. Create a feature branch from `main`.
2. Implement change with tests.
3. Run `cargo test --workspace` and fix failures.
4. Create a concise PR describing the motivation and test plan.

Releasing
1. Set the version in `Cargo.toml` (`[workspace.package]`), run `cargo build` so `Cargo.lock` follows, and move the changelog's "Unreleased" entries under a heading for that version, for example `## [0.2.0] - 2027-01-15`.
2. Merge that change to `main` and wait for CI to pass.
3. Tag the merge commit with `v` plus the same version and push the tag: `git tag v0.2.0 && git push origin v0.2.0`.
4. The Release workflow checks that the tag matches the version, runs every test, builds and packages the program, installs from the package once, and publishes the GitHub release with `SHA256SUMS`. A version with a hyphen, such as `0.1.0-beta`, is published as a pre-release.

Reporting bugs
- Open an issue with: reproduction steps, platform, Rust version, and a small repro if possible.

Security disclosures
- See SECURITY.md for reporting sensitive issues.

Maintainers
- Maintain a single active `main` branch. Use PRs for all changes.
