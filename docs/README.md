# dwave documentation

These pages describe `dwave` in detail. For installation and a quick start, see the [project README](../README.md). `dwave --help` and `dwave <command> --help` list every option.

| Page | Covers |
|---|---|
| [Stellar walkthrough](stellar.md) | Discover and verify work, inspect requirements, watch an issue, and run a maintainer report in an isolated cache |
| [Command reference](commands.md) | Every command, global options, shell completions, and the wave schedule |
| [Finding issues](issues.md) | Filters, presets, query cost, per-repository roll-ups, applicant counts, task categories, and `issue show` |
| [Repositories](repositories.md) | Repository listings, issue farms, merge health, assignment activity, maintainer follow-up, and contribution preparation |
| [GitHub cross-checking](github.md) | `--github`: tokens, cost, the availability rule, Drips applicants, verify and annotate modes |
| [Applications and awards](applications.md) | `applied`: your applications, slot and points estimates, `--exclude-applied`, changes between runs, and award reconciliation |
| [Watching issues](watching.md) | The watchlist, watch events, `--new-since-last`, and scheduled jobs |
| [JSON output and exit codes](json-output.md) | The `dwave/v1` envelope, added fields, explain plans, and exit codes for automation |
| [Configuration](configuration.md) | File locations, configuration keys, and GitHub token resolution |
| [Cache](cache.md) | Cache statistics, pruning, diagnosis, and recovery |

## Rust library

[`crates/wave-core`](../crates/wave-core) exposes the synchronous `Engine`, `HttpWaveSource`, `Gateway` (budget, rate limiting, retries), SQLite `Store`, `Watcher`, `GitHubClient`, and typed `Issue`, `Program`, `Repo`, and `Wave` projections (`TryFrom<&serde_json::Value>`) that retain unrecognized fields in `extra`, with `IssueState` and `WaveStatus` enums that keep unrecognized values in `Unknown(String)`.

## Upgrading from 0.3.1

Run `dwave repos` online once for each query you need offline. The CLI now caches a whole catalogue and cannot reuse individual repository pages from 0.3.1. Rust callers constructing `ListingOptions` can use `..Default::default()` for the new `hold_new` field. When constructing an ordinary `Listing` directly, set `held: None`.

## Design history

The original [design](superpowers/specs/2026-11-24-dwave-design.md) and [implementation plan](superpowers/plans/2026-11-24-implementation.md) for 0.1.0 are kept for history; they do not describe current behavior.
