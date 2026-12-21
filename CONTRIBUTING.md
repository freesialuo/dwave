# Contributing to dwave

## Development

The Cargo workspace separates [`crates/wave-core`](crates/wave-core) from the [`crates/dwave`](crates/dwave) CLI binary. All CI tests run offline, using fixtures, mocks and synthetic sources rather than the live Wave or GitHub APIs:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
cargo test --locked --workspace
node --test scripts/npm-release.test.mjs
```

CI runs the same checks on every pull request and push to `main`, plus the tests and an npm install smoke test on `linux-x64`, `linux-arm64` and `win32-x64`. macOS runners queue much longer, so the two `darwin-*` targets are built and tested only by the release workflow, which covers all five. Most pull requests that only change Markdown, `docs/` or `skills/` skip those jobs. The `CI result` check, the only one `main` requires, passes when every job succeeded or was skipped for such a change.

Changes to the `dwave/v1` JSON structure should preserve backwards compatibility for scripts and the companion skill ([`skills/dwave/SKILL.md`](skills/dwave/SKILL.md)). User documentation lives in [`docs/`](docs/README.md); keep it and the skill in step with behavior changes.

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
