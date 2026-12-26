# dwave

An unofficial, read-only command-line tool and Rust library for discovering, caching, and tracking issues in [Drips Wave](https://www.drips.network) programs.

> [!NOTE]
> `dwave` is not affiliated with or endorsed by Drips. The Wave HTTP API (`https://wave-api.drips.network`) is undocumented and may change without notice. `dwave` never applies to issues or posts comments.

## Features

- **Issue queries** that push filters to Wave where it can and apply the rest locally, with presets, weighted (points × multiplier) ranking, per-repository roll-ups, and `--explain` to show what a query will cost before it runs.
- **A persistent SQLite cache** with client-side rate limiting and per-run request budgets, so repeated queries are cheap and `--offline` works from the cache.
- **Optional GitHub cross-checking** (`--github`) that confirms an issue is still open, unassigned and unclaimed by a pull request, and shows who applied through Drips.
- **Task categories** (`--classify`) based on the issue's labels, title, and available description, with reasons for each match.
- **Repository listings** with available issue counts, templated issue-farm detection, merge health, assignment activity, and a maintainer follow-up report for one wave.
- **Contribution preparation** (`repo inspect`) with commit-pinned evidence for a GitHub repository's stack, toolchain and verification commands, plus optional local tool checks.
- **Your applications**, with estimated slot usage, points, changes between runs, and award reconciliation for a wave. `applied --changes` tracks confirmed applications while flagging individual conflicts for rechecking.
- **An on-demand watchlist** with snapshot history, `dwave/v1` JSON output, and script-friendly exit codes.

## Installation

### npm (recommended)

Install globally with Node.js 22 or newer, or run it without installing:

```sh
npm install -g @freesialuo/dwave
npx @freesialuo/dwave --help
```

The package bundles prebuilt native binaries for `darwin-arm64` (macOS Apple Silicon), `darwin-x64` (macOS Intel), `linux-arm64` and `linux-x64` (Linux glibc, Ubuntu 22.04 baseline), and `win32-x64` (Windows x64).

### From source

```sh
git clone https://github.com/freesialuo/dwave.git
cd dwave
cargo install --path crates/dwave
```

Or run directly from a checkout without installing: `cargo run --release -p dwave -- --help`.

## Quick start

```sh
# Check the schedule in local time before a round starts.
dwave program use stellar
dwave waves --next                                    # next scheduled start
dwave waves --number 12                               # follow one round across status changes
dwave waves --current                                 # empty between rounds

# Find a repository, then query it (a single --repo keeps queries to a few requests).
dwave repos --search wallet --language Rust
dwave repos --limit 100 --page 2                      # 0 requests once the catalogue is cached
dwave issues --repo owner/repo --preset untouched --limit 20

# Count open, unassigned, no-PR issues per repository (one 26-request sync, then free).
dwave sync --scope unassigned
dwave repos --sort available                          # rank repositories by available issues (Wave's view)
dwave repos --sort available --hide-farms             # ...leaving out templated issue farms
dwave issues --preset unassigned --sort weighted --limit 10  # rank individual issues by points × multiplier
dwave issues --preset unassigned --group-by repo
dwave issues --preset unassigned --repo owner/repo --group-by repo --github  # GitHub-verified count
dwave issues --github --unassigned --applicants-wave current --max-applicants 0  # no visible applicants this round
dwave issues --repo owner/repo --unassigned --min-points 100 --explain

# Inspect a specific issue with GitHub cross-checking, then watch it.
dwave issue show 'owner/repo#123' --github
dwave issue show 'owner/repo#123' --body              # include the full description
dwave issue snapshot 'owner/repo#123' --wave current --user example-user --json > issue-123.json
dwave watch add 'owner/repo#123' --note 'Good candidate'
dwave watch list
dwave watch check --github --json

# List the issues you applied to (uses your GitHub token's login, else the last
# login cached; pass --user LOGIN to choose, and check meta.applications.login).
dwave applied

# Review a wave by repository or inspect the history behind each assignment
dwave applied --wave 7 --summary
dwave applied --wave 7 --timeline
```

Replace `owner/repo` and `123` with a real repository and issue number. Issue references accept a Wave UUID, `OWNER/REPO#N`, or a GitHub issue URL. Run `dwave --help` or `dwave <command> --help` for every option, or load [Bash or PowerShell completions](https://github.com/freesialuo/dwave/blob/main/docs/commands.md#shell-completions).

For a complete example covering discovery, GitHub verification, environment checks, watching an issue, and maintainer follow-up, use the [Stellar walkthrough](https://github.com/freesialuo/dwave/blob/main/docs/stellar.md).

## Things to know

- **Wave data is a snapshot.** Wave's PR status lags GitHub and its pending-application counts can stay at zero, so verify candidates with `--github` and on Wave before applying.
- **Applicant counts are visible history.** `--github` counts Drips application comments from every round, and a comment does not mean the application is still pending. Add `--applicants-wave current` or a wave number to count only that round, so issues carried over from earlier rounds are not counted against it. See [Finding issues](https://github.com/freesialuo/dwave/blob/main/docs/issues.md).
- **Open candidates.** Availability filters such as `--preset unassigned` exclude work Wave has completed or settled, even when GitHub still shows it as open. [Refresh older listings once after upgrading](https://github.com/freesialuo/dwave/blob/main/docs/cache.md#refreshing-older-candidate-listings).
- **Drips links.** `issue show` explains when an issue is closed or completed instead of offering the application form. JSON retains verified `wave_url` and `apply_url` links for scripts. Check your eligibility on Drips.
- **Requests are budgeted.** Each run has a request budget, 50 by default (`max_requests`); a first full sync that needs more raises it by itself, up to 400, unless you pass `--max-requests`, which is a strict cap. Program-wide queries sync tens of pages on a cold cache; a single `--repo OWNER/REPO` keeps most queries to a few requests, and `--explain` shows the cost first.
- **GitHub features use your token** from `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth login`. Without one, `--github` falls back to the REST API at about 2 requests per uncached issue.
- **For scripts**, use `--json` or `--ndjson`, always check `meta.partial` and `meta.warnings`, and treat exit code `10` as "changes found" for `watch check`, `applied --changes` and `issues --new-since-last`.

## Documentation

The [user guide](https://github.com/freesialuo/dwave/blob/main/docs/README.md) covers each area in detail:

- [Command reference](https://github.com/freesialuo/dwave/blob/main/docs/commands.md): commands, global options, and the wave schedule
- [Finding issues](https://github.com/freesialuo/dwave/blob/main/docs/issues.md): filters, presets, query cost, and roll-ups
- [Repositories](https://github.com/freesialuo/dwave/blob/main/docs/repositories.md): listings, issue farms, merge health, and assignment activity
- [Contribution preparation](https://github.com/freesialuo/dwave/blob/main/docs/repositories.md#contribution-preparation) and [maintainer follow-up](https://github.com/freesialuo/dwave/blob/main/docs/repositories.md#maintainer-follow-up)
- [GitHub cross-checking](https://github.com/freesialuo/dwave/blob/main/docs/github.md): availability, applicants, and limits
- [Applications and awards](https://github.com/freesialuo/dwave/blob/main/docs/applications.md): slots, points, assignment history, summaries, changes, and reconciliation
- [Watching issues](https://github.com/freesialuo/dwave/blob/main/docs/watching.md): watch events and scheduled jobs
- [JSON output and exit codes](https://github.com/freesialuo/dwave/blob/main/docs/json-output.md)
- [Configuration](https://github.com/freesialuo/dwave/blob/main/docs/configuration.md) and [cache recovery](https://github.com/freesialuo/dwave/blob/main/docs/cache.md)

## Agent skill and Rust library

- [`skills/dwave/SKILL.md`](https://github.com/freesialuo/dwave/blob/main/skills/dwave/SKILL.md) gives AI coding agents concise rules and JSON recipes for driving `dwave`.
- [`crates/wave-core`](https://github.com/freesialuo/dwave/tree/main/crates/wave-core) is the library behind the CLI: a synchronous engine, Wave and GitHub clients, and the SQLite store. See the [user guide](https://github.com/freesialuo/dwave/blob/main/docs/README.md#rust-library) for its main types.

## Contributing

See [CONTRIBUTING.md](https://github.com/freesialuo/dwave/blob/main/CONTRIBUTING.md) for tasks to pick up, how to reproduce and test a change, and how to submit it for review.

## License

Licensed under either the [MIT License](https://github.com/freesialuo/dwave/blob/main/LICENSE-MIT) or the [Apache License, Version 2.0](https://github.com/freesialuo/dwave/blob/main/LICENSE-APACHE), at your option.

### Disclaimer

`dwave` is an independent, community-maintained project. It is not an official Drips product and is not affiliated with, endorsed by, or supported by Drips or the operators of any Wave program. "Drips" and "Wave" are used only to describe what the tool works with.

The software is provided "as is", without warranty of any kind, as set out in the licenses above. Wave data, applicant counts, slot and point estimates, and every other result it reports may be incomplete, stale, or wrong, and they are not an authoritative record of any program. Always confirm on Drips and GitHub before you act on them. You use `dwave` at your own risk, and you are responsible for following the terms and rate limits of Drips, GitHub, and any Wave program you take part in. The authors are not liable for any claim, damages, or other liability arising from its use, including missed or rejected applications and lost rewards.
