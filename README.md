# dwave

An unofficial, read-only command-line tool and Rust library for discovering, caching, and tracking issues in [Drips Wave](https://www.drips.network) programs.

> [!NOTE]
> `dwave` is not affiliated with or endorsed by Drips. The Wave HTTP API (`https://wave-api.drips.network`) is undocumented and may change without notice. `dwave` never applies to issues or posts comments.

`dwave` combines server-filtered and local issue queries, a persistent SQLite cache with client-side rate limiting and request budgets, optional GitHub cross-checking, and an on-demand watchlist with snapshot history and script-friendly exit codes.

## Installation

### From npm (recommended)

Install globally with Node.js 22 or newer:

```sh
npm install -g @freesialuo/dwave
dwave --help
```

Or run without installing globally:

```sh
npx @freesialuo/dwave --help
```

The `@freesialuo/dwave` package bundles prebuilt native binaries for:

- `darwin-arm64` (macOS Apple Silicon)
- `darwin-x64` (macOS Intel)
- `linux-arm64` (Linux glibc, Ubuntu 22.04 baseline)
- `linux-x64` (Linux glibc, Ubuntu 22.04 baseline)
- `win32-x64` (Windows x64)

### From source (Rust)

Clone the repository and build with Cargo:

```sh
git clone https://github.com/freesialuo/dwave.git
cd dwave
cargo install --path crates/dwave
dwave --help
```

Or run directly from a checkout without installing:

```sh
cargo run --release -p dwave -- --help
```

## Quick Start

```sh
# Select a Wave program and view its active wave.
dwave program use stellar
dwave waves --current

# Find a repository, then query it (a single --repo keeps queries to a few requests).
dwave repos --search wallet --language Rust
dwave repos --limit 100 --page 2                      # page through every repository
dwave issues --repo owner/repo --preset untouched --limit 20

# Count open, unassigned, no-PR issues per repository (one 26-request sync, then free).
dwave sync --scope unassigned
dwave issues --preset unassigned --group-by repo
dwave issues --repo owner/repo --unassigned --min-points 100 --explain

# Inspect a specific issue with GitHub cross-checking, then watch it.
dwave issue show 'owner/repo#123' --github
dwave watch add 'owner/repo#123' --note 'Good candidate'
dwave watch list
dwave watch check --github --json
```

Replace `owner/repo` and `123` with a real repository and issue number. Issue references (`<ref>`) accept a Wave UUID, `OWNER/REPO#N`, or a GitHub issue URL (`https://github.com/OWNER/REPO/issues/N`).

## CLI Reference

Run `dwave <command> --help` for full option details on any subcommand.

### Commands

| Command | Description |
|---|---|
| `dwave program show [<slug>]` | Show details for `<slug>` or the active program |
| `dwave program use <slug>` | Persist `<slug>` as `default_program` |
| `dwave waves [--current]` | List waves in the selected program with their USD budget (`--current` filters to active waves) |
| `dwave repos [--search <text>] [--language <lang>]... [--sort issues\|stars\|forks] [--limit <n>] [--page <n>]` | List the program's repositories with points multipliers and tags (default sort `issues`, default limit `20`, max `100`; `--page` walks the rest) |
| `dwave issues [filters] [options]` | Query issues (after an implicit refresh when stale) |
| `dwave issues [filters] --group-by repo` | Count matching issues, points, and weighted points (points × multiplier) per repository over the whole matching set |
| `dwave issues [filters] --all` | Return every matching issue at once (pair with `--ndjson`) |
| `dwave sync [--scope <preset>] [filters] [--full] [--explain]` | Populate or refresh the local cache for a scope |
| `dwave issue show <ref> [--github]` | Inspect one issue (with optional GitHub state, assignees, and timeline PRs) |
| `dwave watch add <ref>... [--note <text>]` | Add one or more issues to the local watchlist |
| `dwave watch rm <ref>...` | Remove one or more issues from the watchlist |
| `dwave watch list` | List watched issues and their notes |
| `dwave watch check [--github]` | Refresh watched issues and report changes since the last snapshot |
| `dwave watch log [<ref>] [--since <dur>]` | Show snapshot and change history (default `--since 7d`) |
| `dwave preset list` | List built-in and saved filter presets with estimated costs |
| `dwave preset save <name> [filters]` | Save a custom filter preset in `config.toml` |
| `dwave preset rm <name>` | Delete a custom preset or hide a built-in preset |
| `dwave cache stats` | Show row counts across the local SQLite cache |
| `dwave cache prune [--older-than <dur>]` | Prune cached entries older than `<dur>` (default `30d`) |
| `dwave config get <key>` | Read a configuration setting |
| `dwave config set <key> <value>` | Validate and persist a configuration setting |

### Global Options

| Option | Env / Notes |
|---|---|
| `--program <slug>` | Override `default_program` for one invocation (positional `<slug>` on `program show` takes precedence) |
| `--json` | Emit a single `dwave/v1` JSON envelope (conflicts with `--ndjson`) |
| `--ndjson` | Stream one `dwave/v1` JSON envelope per record |
| `--db <path>` | Override the SQLite cache path (`DWAVE_DB` env var, else platform data dir) |
| `--config <path>` | Override the TOML config path (`DWAVE_CONFIG` env var, else platform config dir) |
| `-v`, `--verbose` | Print request, retry, `304` unchanged, and byte metrics to `stderr` |
| `--no-color` | Disable ANSI color in human output (also respects `NO_COLOR`) |
| `--fresh` | Bypass TTLs and refresh requested data (conflicts with `--offline`) |
| `--offline` | Serve strictly from the local cache without network requests |
| `--max-requests <n>` | Override the per-invocation HTTP request cap (`>= 1`, includes retries and GitHub calls) |

To isolate a run (a scratch cache, CI, or an agent sandbox), set `--db` / `DWAVE_DB` and `--config` / `DWAVE_CONFIG` to scratch paths; there is no need to override `HOME`.

### Filtering, Presets, and Query Modes

`dwave issues` and `dwave sync` support `--preset <name>` / `--scope <preset>` plus explicit filter flags. Explicit flags override preset fields; repeating `--repo` or `--label` replaces the preset's corresponding list. `issues` also accepts `--sort updated|points|created` (default `updated`), `--limit <n>` (default `20`), `--page <n>` (default `1`), `--group-by repo`, `--all`, `--new-since-last`, `--github`, `--full`, and `--explain`.

**Server-pushed vs. local filters:**

- **Server-pushed** (evaluated remotely and re-checked locally): `--state <state|all>` (default `open`), `--never-applied` / `--has-applications`, `--has-pr` / `--no-pr`, and a single `--repo <OWNER/REPO>`. On a cold cache, a single `--repo` costs one extra request to resolve its Wave repository UUID (cached afterwards, and skipped if `dwave repos` already listed it); a repository outside the program is an error that points to `dwave repos --search`. `--offline` never resolves remotely, and `--explain` (which makes no requests) shows the program-wide plan until the UUID is cached, so run `dwave repos --search` first to see the narrowed plan.
- **Local-only** (require syncing the matching remote scope first): `--pending <N|N..=M|..=M|N..>`, `--assigned` / `--unassigned` (`--unassigned` also narrows the synced scope to issues with no Wave applicant assigned; the local check also counts GitHub assignees), `--min-points <n>`, `--max-points <n>`, repeatable `--label <name>` (AND), multiple different `--repo <OWNER/REPO>` values (OR over the program-wide scope, so expensive; run one `--repo` at a time for cheap queries), `--updated-since <dur>`, and `--sort points|created`.

**Title search.** `issues --search TEXT` matches a case-insensitive, literal substring of the issue title. For example, `--search Card` matches `ProposalCard`. Use a single `--repo OWNER/REPO` to keep the scan small. Searches share cached listings across keywords. A complete program-wide search with `--all` can exceed the default request budget, so use `--explain` to inspect its cost.

**Execution modes (inspect with `--explain` without making requests; the plan lists the `remote` query, the `local` filters applied to cached rows, the estimated requests, whether the cache is fresh, what the next run would fetch, and the request budget):**

- **Passthrough**: When every active filter and sort is server-pushable (and `--full`, `--new-since-last`, `--group-by`, and `--all` are not set), `dwave` fetches only enough pages to satisfy `--limit` and `--page`. A paged program-wide title search scans issues in update order until it confirms a match on the next page, exhausts the scope, or reaches its request budget. After a budget stop, repeat the query to continue from the saved cursor. For a paged program-wide search, `--fresh` restarts at the newest issues.
- **Scoped sync**: For repository title searches, whole-set queries, and filters or sorts that require a synced listing, `dwave` syncs the narrowest remote scope into SQLite. Subsequent runs within `listing_ttl` make zero requests; afterwards they run incremental `updatedAt` syncs with an overlap window (`overlap`) and an automatic full resync every `full_interval` (24h) when the estimated page count fits the remaining budget. If `--max-requests` is hit mid-sync, `dwave` saves the cursor so the next run resumes and marks `meta.partial = true`. If a scope's full sync cannot fit the remaining budget, the error suggests a concrete value: rerun once with `--max-requests N` (later runs sync incrementally), or narrow with `--repo OWNER/REPO`. Overlapping runs in separate processes take an advisory scope lock and fall back to cached results with a warning rather than fetching twice.

**Built-in presets (`dwave preset list`):**

| Preset | Filter | Cost on a fresh cache (program-wide) | Notes |
|---|---|---|---|
| `untouched` | `state=open`, `--never-applied`, `--no-pr` | 1 page (passthrough); ~38 pages when synced (`--new-since-last`, `--full`, `--sort points\|created`) | Open issues with no Wave PR link |
| `open-pending-0` | `state=open`, `--pending 0`, `--unassigned`, `--no-pr` | ~25 pages | Same results as `unassigned` in practice (see below) |
| `unassigned` | `state=open`, `--unassigned`, `--no-pr` | ~25 pages | Open unassigned issues with no Wave PR link |
| `high-value` | `state=open`, `--unassigned`, `--min-points <high_value_min_points>` | ~32 pages | Fits the default budget of 50 requests. Default threshold is `200`, the official High tier (configurable via `dwave config set high_value_min_points <n>`) |
| `repo` | `state=open` | repository-dependent | Requires at least one `--repo OWNER/REPO` |

Page counts are rough figures for the Stellar program (about 930 repositories and 8,000 open issues, 100 issues per page) and grow with the program. Adding a single `--repo OWNER/REPO` makes any preset cheap (about 2–3 requests on a fresh cache). Later runs within `listing_ttl` are free, and incremental syncs usually take a few requests.

- **Applications are invisible.** The public API reports no applications (pending counts are always `0`, and `--has-applications` matches nothing), so `--pending`, `--never-applied` / `--has-applications`, and `open-pending-0` cannot tell whether anyone has applied. Check the issue on Wave before applying.
- **Wave PR status lags GitHub.** In a sample of 238 untouched issues, about 4–6% already had an open GitHub PR that closes them (mostly days to two weeks old), because a new PR does not refresh the Wave issue. `issues` queries that filter on no PR (`--no-pr`, `untouched`, `unassigned`, `open-pending-0`) without `--github` add a warning when they list results (on `stderr`, or in `meta.warnings` with `--json`); verify candidates with `--github` before applying.

When saving a preset with `dwave preset save`, omitted `--state` defaults to `open`; pass `--state all` to match any state.

**Discover a repo, then narrow:**

```sh
dwave repos --search wallet --language Rust        # fuzzy over repo names; caches repo UUIDs
dwave issues --repo owner/name --preset high-value  # ~2-3 requests instead of ~34
dwave issue show 'owner/name#123' --github         # confirm no open PR on GitHub
dwave watch add 'owner/name#123'                   # track one issue, or poll the repo:
dwave issues --repo owner/name --preset untouched --new-since-last
```

`dwave repos` shows each repository's open issue count, points remaining, points multiplier, languages, and tags; it supports `--json` / `--ndjson`, is cached for `listing_ttl` per page, and honors `--fresh`, `--offline`, and `--max-requests`. Each page costs one request (at most `--limit 100` repositories); the footer and the JSON `page` object (`pages`, `next_page`) say which `--page` to request next.

**Roll up issues per repository:** `--group-by repo` counts the whole matching set rather than one page, so it always runs as a scoped sync on the same cache scope as `dwave sync --scope <preset>`. Sync once (the `unassigned` scope takes about 26 requests for Stellar, within the default budget of 50), then roll up and drill in for free while the cache is fresh:

```sh
dwave issues --preset unassigned --group-by repo --explain  # cost, cache state, and budget; no requests
dwave sync --scope unassigned                               # ~26 requests on a fresh cache
dwave issues --preset unassigned --group-by repo            # 0 requests: issues, points, weighted points per repo
dwave issues --preset unassigned --repo owner/name          # 0 requests: drill into one repository
dwave --ndjson issues --preset unassigned --all             # every matching issue, one envelope per line
```

Groups are ordered by issue count; `--limit` / `--page` page the groups (default: all of them on one page, so `--page` needs `--limit`). `--all` returns every matching issue and cannot be combined with `--limit`, `--page`, or `--group-by`. Neither works with `--github` or `--new-since-last`. If the request budget runs out mid-sync, the results are marked partial with a warning saying how much of the scope is cached; rerun to continue.

## JSON Output, Watch Events, and Automation

### `dwave/v1` Envelope

Passing `--json` outputs a single JSON document; `--ndjson` emits one envelope per record for array views:

```json
{
  "schema": "dwave/v1",
  "meta": {
    "program": "stellar",
    "as_of": "2026-11-24T21:00:00Z",
    "partial": false,
    "warnings": [],
    "requests": 2,
    "retries": 0,
    "not_modified": 0,
    "bytes": 18432
  },
  "data": [],
  "page": {
    "page": 1,
    "limit": 20,
    "total": 42,
    "pages": 3,
    "next_page": 2
  }
}
```

For title searches, `page.total_exact: false` means `total` counts confirmed matches so far and `pages` is a lower bound. The field is omitted once the total is exact. A search advertises `next_page` only after confirming a match on that page. If `meta.partial` is true and `next_page` is null, check the warnings before concluding there are no more matches. With `--group-by repo`, `data` holds one `{"repo", "repo_id", "issues", "points", "weighted_points"}` record per repository and `page` counts repositories.

Always inspect `meta.partial`, `meta.as_of`, and `meta.warnings` before treating results as complete.

### Watch Events

`watch check` refreshes each watched issue via the single-issue endpoint (respecting `issue_ttl`), optionally enriches via GitHub (`--github`), and diffs against the previous snapshot:

- `applications_changed` (`from`, `to`)
- `assigned` (`who`) / `unassigned`
- `assignees_changed` (`from`, `to`)
- `pr_linked` (`url`) / `pr_unlinked` (`url`)
- `state_changed` (`from`, `to`)
- `points_changed` (`from`, `to`)
- `github_changed` (`from`, `to`)
- `disappeared` / `reappeared`

The first successful `watch check` for an issue seeds its baseline snapshot without emitting changes. Similarly, `issues --new-since-last` seeds its baseline on the first complete run (returning no items) and delivers newly seen matches on subsequent runs, retaining any matches not yet delivered across pages. Seeding a program-wide scope is heavy: `issues --preset untouched --new-since-last` took about 40 requests (~11 MB) on a fresh cache, then about 3 requests (~0.7 MB) per run afterwards. Add `--repo OWNER/REPO` for a narrow watch that seeds in a few requests, or give the seeding run a larger `--max-requests` if needed.

### Exit Codes & Scheduled Jobs

| Exit Code | Meaning |
|---|---|
| `0` | Success (for `watch check` and `issues --new-since-last`: complete check with no changes) |
| `10` | Confirmed changes found (`watch check` or `issues --new-since-last`, even when `meta.partial` is `true`) |
| `1` | Runtime error, or a partial `watch check` / `--new-since-last` run with no confirmed changes |
| `2` | CLI usage or validation error |

Watch checks run on demand; invoke `dwave` from `cron`, `launchd`, or CI and handle exit code `10` explicitly (the `if` condition below is safe under `set -e`):

```sh
if dwave --json watch check --github > watch-changes.json; then
  echo "No changes"
else
  status=$?
  case "$status" in
    10) echo "Changes found; inspect watch-changes.json" ;;
    *) echo "Watch check failed ($status)" >&2; exit "$status" ;;
  esac
fi
```

Replace `watch check --github` with `issues --repo OWNER/REPO --preset untouched --new-since-last` for scheduled discovery. One job per repository keeps each run cheap; a program-wide job works too, but its first run uses about 40 of the default 50 requests, so seed it once by hand (with a larger `--max-requests` if the program has grown).

## Configuration & GitHub Access

`dwave` stores configuration in TOML (`config.toml` in the platform config directory, e.g. `~/Library/Application Support/dwave/config.toml` on macOS or `~/.config/dwave/config.toml` on Linux) and cache data in SQLite (`dwave.db` in the platform data directory).

### Configuration Keys

Durations accept `<n>s`, `<n>m`, `<n>h`, `<n>d`, or `<n>w`.

| Key | Default | Meaning |
|---|---|---|
| `default_program` | `"stellar"` | Default Wave program slug |
| `program_ttl` | `"7d"` | Cache TTL for program metadata |
| `waves_ttl` | `"6h"` | Cache TTL for wave listings |
| `listing_ttl` | `"10m"` | Cache TTL for issue query scopes |
| `issue_ttl` | `"5m"` | Cache TTL for single-issue refreshes (`issue show`, `watch check`) |
| `github_ttl` | `"30m"` | Cache TTL for GitHub issue and timeline checks |
| `overlap` | `"10m"` | Lookback overlap for incremental `updatedAt` syncs |
| `full_interval` | `"24h"` | Interval for automatic full resyncs when within request budget |
| `max_requests` | `50` | Default per-invocation HTTP request budget |
| `wave_rate` | `2.0` | Token-bucket rate limit (requests/sec) for `wave-api.drips.network` |
| `wave_burst` | `4` | Token-bucket burst size for `wave-api.drips.network` |
| `high_value_min_points` | `200` | Minimum points used by the built-in `high-value` preset |
| `hidden_presets` | `[]` | Built-in preset names hidden by `dwave preset rm` |

### GitHub Cross-Checking & Caveats

- **Token resolution**: When a GitHub API request is needed, `dwave` uses the first nonempty value from `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth token --hostname github.com`. Without a token it makes anonymous requests (60 requests/hour) and emits a warning.
- **Conditional caching**: `--github` fetches `/repos/{owner}/{repo}/issues/{n}` and `/timeline` using `If-None-Match` (`ETag` / `304 Not Modified`) and caches results in SQLite.
- **Cold reference lookups**: Resolving an uncached `OWNER/REPO#N` or GitHub issue URL may fetch the public GitHub issue title even without `--github` to narrow Wave's search before verifying an exact repo/number match. `--offline` suppresses that lookup.
- **Wave snapshot caveats**: Wave data can change between requests, and a missing Wave `prLink` does not prove no PR exists on GitHub. Always check `--github` and verify availability on Wave and GitHub before applying.

## Companion Agent Skill & Rust Library

- **Agent Skill**: [`skills/dwave/SKILL.md`](https://github.com/freesialuo/dwave/blob/main/skills/dwave/SKILL.md) provides concise rules and JSON recipes for AI coding agents driving `dwave`.
- **Rust Library (`wave-core`)**: [`crates/wave-core`](https://github.com/freesialuo/dwave/tree/main/crates/wave-core) exposes the synchronous `Engine`, `HttpWaveSource`, `Gateway` (budget, rate limiting, retries), SQLite `Store`, `Watcher`, `GitHubClient`, and typed `Issue`, `IssueState`, `Program`, `Repo`, `Wave`, and `WaveStatus` projections (`TryFrom<&serde_json::Value>`) that retain unrecognized fields in `extra`.

## Development

The Cargo workspace separates [`crates/wave-core`](https://github.com/freesialuo/dwave/tree/main/crates/wave-core) from the [`crates/dwave`](https://github.com/freesialuo/dwave/tree/main/crates/dwave) CLI binary. All CI tests run offline against recorded fixtures rather than the live Wave API:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
node --test scripts/npm-release.test.mjs
```

Changes to the `dwave/v1` JSON structure should preserve backwards compatibility for scripts and the companion skill.

## Releasing

Tag pushes matching `vX.Y.Z` or `vX.Y.Z-<prerelease>` (without build metadata) trigger [`.github/workflows/release.yml`](https://github.com/freesialuo/dwave/blob/main/.github/workflows/release.yml):

1. Update `[workspace.package].version` in `Cargo.toml` and `"version"` in `npm/package.json` to the same SemVer string, refresh `Cargo.lock` (`cargo check --workspace`), and run the checks above plus:
   ```sh
   node scripts/npm-release.mjs validate vX.Y.Z
   ```
2. Create a signed commit and matching signed tag, then push both to GitHub:
   ```sh
   git tag -s vX.Y.Z -m "vX.Y.Z"
   git push origin main vX.Y.Z
   ```
3. GitHub Actions builds and smoke-tests all five native targets (`linux-x64`, `linux-arm64`, `darwin-x64`, `darwin-arm64`, `win32-x64`), packs `@freesialuo/dwave`, verifies archive contents and SHA-512 integrity, uploads the `npm-package` artifact, and publishes via npm OIDC trusted publishing (`NPM_TRUSTED_PUBLISHING_ENABLED=true`, `npm` environment) with SLSA provenance—using dist-tag `latest` for stable versions and `next` for prereleases. Rerunning a tag workflow succeeds as a no-op only if the registry tarball integrity matches byte-for-byte.
4. The `npm` environment requires a maintainer's approval: the publish job waits until a required reviewer approves it under **Review deployments** on the workflow run page.
5. After publishing, npm may take several minutes to process the release. The version metadata can appear before the tarball, which may return `404` until processing finishes; confirm with `npm view @freesialuo/dwave@X.Y.Z dist.integrity` and a fresh `npm pack @freesialuo/dwave@X.Y.Z`.

## License

Licensed under either the [MIT License](https://github.com/freesialuo/dwave/blob/main/LICENSE-MIT) or the [Apache License, Version 2.0](https://github.com/freesialuo/dwave/blob/main/LICENSE-APACHE), at your option.
