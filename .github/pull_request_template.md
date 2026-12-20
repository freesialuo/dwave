<!--
Use a Conventional Commits title, for example `fix: handle empty repository listings`
or `docs: clarify --offline behavior`. Pull requests are squash-merged, so the title
becomes the commit message. See CONTRIBUTING.md for details.
-->

## Summary

<!-- What does this change do, and why? -->

Closes #

## Testing

<!-- How did you verify the change? Mention new or updated tests. -->

## Checklist

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --locked --workspace --all-targets -- -D warnings`
- [ ] `cargo test --locked --workspace`
- [ ] `node --test scripts/npm-release.test.mjs` (only if `npm/` or `scripts/` changed)
- [ ] User-visible behavior changes are reflected in `README.md`, `docs/`, and `skills/dwave/SKILL.md`
