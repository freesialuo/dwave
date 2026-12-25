# Contributing to dwave

## Pick a task

Check the linked issue and open pull requests for work already in progress. On an existing issue, comment with the slice you plan to tackle, how you can reproduce it, and the test you intend to add. For an unfiled task below, discuss the scope in a GitHub issue before starting a substantial change. Follow the repository or program's assignment process when one applies.

| Task | Scope and acceptance | Test starting point |
|---|---|---|
| [#39 Refresh legacy `--no-pr` listings](https://github.com/freesialuo/dwave/issues/39) | Verify an affected listing on its first online sync within budget, and keep the offline or budget-stop warning until verification succeeds. Preserve other scopes and tracking baselines. | Seed an old listing, compare its refreshed IDs with a clean full sync, and test an offline read and budget interruption. |
| [#40 Explain conflicting PR filters](https://github.com/freesialuo/dwave/issues/40) | Reconcile or explain the difference between Wave's PR classification and a visible PR URL. Keep verified exclusions and show when the remote classification differs from the visible link. | Model a null-link row in Wave's positive set and a historical merged PR in its negative set. Compare paged and full listings. |
| [#41 Give scoped budget guidance](https://github.com/freesialuo/dwave/issues/41) | Identify the unresolved repository lookup under a tight cap, with a retry message that reflects that scope and preserves the cap. | Use a large synthetic program with one small repository, then test a cold stop and a retry from the saved probe. |
| Suggested: document a PowerShell scheduled watcher | Extend [scheduled jobs](docs/watching.md#scheduled-jobs) with a PowerShell recipe using a dedicated cache, an explicit cap, and exit-code handling for confirmed changes and partial output. | Use a stub `dwave` command to replay JSON and exit codes `0`, `1`, and `10`. Run the example paths from a directory with spaces. |
| Suggested: test the npm launcher failure paths | Cover the diagnostic for an unsupported target and the error for a missing native binary. Check that the launcher forwards arguments and preserves the native exit status. | Drive `npm/bin/dwave.cjs` with Node's test runner and synthetic target or spawn behavior. Use a temporary package copy and keep the tests offline. |
| Suggested: generate shell completion scripts | Add an opt-in command that emits completions from the actual CLI argument definitions, with documentation for one POSIX shell and PowerShell. Completions should work offline and print to stdout for the user to install. | Check that current subcommands and global flags are present and that an unsupported shell produces a usage error. Test the generated script for both shells. |

## Reproduce a problem

1. Record the `dwave --version` output, OS, exact command, expected result, actual result, and exit code. Use the binary built from your checkout when testing a source change.
2. Point `DWAVE_DB` and `DWAVE_CONFIG` at scratch paths. Preserve the order that triggers the issue, including initial online runs, `--offline`, `--fresh`, or `--full` if it depends on cache state. Record the first failing observation.
3. When Wave and GitHub disagree, link the public records and give the program, wave number and UTC observation time. Include the smallest output excerpt that shows the difference, with `meta.partial`, `meta.warnings`, `meta.as_of`, `meta.requests`, and any relevant source timestamps. Mention whether the GitHub check was authenticated and which scope or request budget you used. Remove tokens, private URLs, application text, and local personal data. Link an existing issue when it already tracks the same discrepancy.
4. Turn reproducible differences into a synthetic fixture or a mock in `crates/wave-core/tests/` or `crates/dwave/tests/`. Assert the expected IDs, evidence, status or request count from the fixture. Use real upstream data for a separate manual confirmation because it can change between runs.

## Development

The Cargo workspace separates [`crates/wave-core`](crates/wave-core) from the [`crates/dwave`](crates/dwave) CLI binary. Start with a focused test such as `cargo test --locked -p wave-core --test it sync_budget` or `cargo test --locked -p dwave --test it repo_resolution`. Confirm a new regression test fails for the expected reason before changing behavior. All CI tests run offline against fixtures, mocks and synthetic sources. Run the full checks after the fix.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
cargo test --locked --workspace
node --test scripts/npm-release.test.mjs
```

CI runs the same checks on every pull request and push to `main`, plus the tests and an npm install smoke test on `linux-x64`, `linux-arm64` and `win32-x64`. macOS runners queue much longer, so the two `darwin-*` targets are built and tested only by the release workflow, which covers all five. Most pull requests that only change Markdown, `docs/` or `skills/` skip those jobs. The `CI result` check, the only one `main` requires, passes when every job succeeded or was skipped for such a change.

Changes to the `dwave/v1` JSON structure should preserve backwards compatibility for scripts and the companion skill ([`skills/dwave/SKILL.md`](skills/dwave/SKILL.md)). User documentation lives in [`docs/`](docs/README.md); keep it and the skill in step with behavior changes.

## Submit for review

Open one focused pull request against `main` and link the issue or discussion. Describe the behavior before and after, the tests you ran, and any limits or upstream behavior that remain. For a CLI change, give a reproducible command and expected output or fixture. A reviewer should be able to check the PR head with `cargo build --locked -p dwave`, run the resulting `target/debug/dwave` (`target/debug/dwave.exe` on Windows) against a separate cache, and reproduce the acceptance case. Check the final CI result after the last push. See the [Stellar walkthrough](docs/stellar.md) for an example of setting up an isolated cache and recording evidence.

## Releasing

This section is for maintainers. Tag pushes matching `vX.Y.Z` or `vX.Y.Z-<prerelease>` (without build metadata) trigger [`.github/workflows/release.yml`](.github/workflows/release.yml):

1. Update `[workspace.package].version` in `Cargo.toml` and `"version"` in `npm/package.json` to the same SemVer string, refresh `Cargo.lock` (`cargo check --workspace`), and run the checks above plus:
   ```sh
   node scripts/npm-release.mjs validate vX.Y.Z
   ```
2. Open a `chore(release): X.Y.Z` pull request with those changes. `main` only accepts squash-merged pull requests. After it merges, tag the merge commit with a signed tag and push the tag:
   ```sh
   git fetch origin
   git tag -s vX.Y.Z -m "vX.Y.Z" origin/main
   git push origin vX.Y.Z
   ```
3. GitHub Actions builds and smoke-tests all five native targets (`linux-x64`, `linux-arm64`, `darwin-x64`, `darwin-arm64`, `win32-x64`), packs `@freesialuo/dwave`, verifies archive contents and SHA-512 integrity, uploads the `npm-package` artifact, and publishes via npm OIDC trusted publishing (`NPM_TRUSTED_PUBLISHING_ENABLED=true`, `npm` environment) with SLSA provenance—using dist-tag `latest` for stable versions and `next` for prereleases. Rerunning a tag workflow succeeds as a no-op only if the registry tarball integrity matches byte-for-byte.
4. The `npm` environment requires a maintainer's approval: the publish job waits until a required reviewer approves it under **Review deployments** on the workflow run page.
5. After publishing, npm may take several minutes to process the release. The version metadata can appear before the tarball, which may return `404` until processing finishes; confirm with `npm view @freesialuo/dwave@X.Y.Z dist.integrity` and a fresh `npm pack @freesialuo/dwave@X.Y.Z`.
