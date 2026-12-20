# Security Policy

## Supported versions

Only the latest release of dwave receives security fixes. Please upgrade before reporting.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Instead, report it privately through
GitHub's private vulnerability reporting:

<https://github.com/freesialuo/dwave/security/advisories/new>

Include the affected version, your platform, steps to reproduce, and the impact you expect.

## Scope

dwave only reads from the Wave and GitHub APIs; it never writes to either. Reports are most
useful in these areas:

- **Token handling:** a GitHub token (`GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth`) leaking into
  output, logs, error messages, or the local cache.
- **Local cache and config:** the SQLite cache and TOML config, including how their paths are
  resolved and what is stored in them.
- **Distribution:** the npm package `@freesialuo/dwave`, its prebuilt binaries, and the release
  pipeline that builds and publishes them.

Out of scope: bugs or data exposure in Wave or GitHub themselves, and incorrect results caused
by changes to the undocumented Wave API (please file those as regular bug reports).

## What to expect

dwave has a single maintainer and handles reports on a best-effort basis. Reports are
acknowledged as soon as possible, reporters are kept informed while a fix is prepared, and
credited in the advisory unless they prefer otherwise.
