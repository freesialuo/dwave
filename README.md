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
dwave issues --repo owner/repo --unassigned --min-points 100 --explain

# Inspect a specific issue with GitHub cross-checking, then watch it.
dwave issue show 'owner/repo#123' --github
dwave issue show 'owner/repo#123' --body              # include the full description
dwave watch add 'owner/repo#123' --note 'Good candidate'
dwave watch list
dwave watch check --github --json
```

Replace `owner/repo` and `123` with a real repository and issue number. Issue references (`<ref>`) accept a Wave UUID, `OWNER/REPO#N`, or a GitHub issue URL (`https://github.com/OWNER/REPO/issues/N`).

### A read-only check-in

Run these on demand. Replace the example repository, issue and wave number. Checks write only to the local cache.

```sh
dwave applied --wave current --changes --github --json
dwave issues --repo org/project --unassigned --github --max-applicants 1
dwave issue show 'org/project#42' --github
dwave repos --repo org/project --activity --wave current
dwave applied --wave 3 --reconcile --json
```

For automation, handle exit 10 before treating a nonzero exit as an error. Inspect `meta.partial` on every run. Ordinary `applied` listings and reconciliation leave the changes baseline alone.

## CLI Reference

Run `dwave <command> --help` for full option details on any subcommand.

### Commands

| Command | Description |
|---|---|
| `dwave program show [<slug>]` | Show details for `<slug>` or the active program |
| `dwave program use <slug>` | Persist `<slug>` as `default_program` |
| `dwave waves [--current\|--next\|--number <N>]` | List the program schedule with USD budgets, local dates and a countdown. Select active waves, the next start, or a specific wave number. |
| `dwave repos [--search <text>] [--language <lang>]... [--sort issues\|stars\|forks\|available\|weighted] [--limit <n>] [--page <n>]` | List the program's repositories with open and available issue counts, points left, multipliers, and tags, sorted over every matching repository (default sort `issues`, default limit `20`, max `100`; `--page` walks the rest) |
| `dwave repos --repo OWNER/REPO --activity --wave current` | Summarize observed assignment events in one wave |
| `dwave repos --health` / `dwave repos --sort merge-speed [--candidates <n>] [--candidates-by <sort>]` | Add GitHub merge health (merged PRs, median and p75 hours to merge, outside authors, closed-unmerged share, open PRs, last merge over 30 days) to the listed page, or rank the top `--candidates` (default `30`) repositories by median merge time; needs a GitHub token, 1 GraphQL request per 20 uncached repositories |
| `dwave issues [filters] [options]` | Query issues (after an implicit refresh when stale); `--github` keeps only GitHub-verified available issues when the filter asks for them, and otherwise annotates rows unless you set `--max-applicants` |
| `dwave issues [filters] --group-by repo` | Count matching issues, points, and weighted points (points × multiplier) per repository over the whole matching set (with `--github`, only confirmed matches) |
| `dwave issues [filters] --all` | Return every matching issue at once (pair with `--ndjson`) |
| `dwave sync [--scope <preset>] [filters] [--full] [--explain]` | Populate or refresh the local cache for a scope |
| `dwave issue show <ref> [--github] [--body]` | Inspect one issue with labels and weighted points. Include the description with `--body` and verify availability with `--github`. An `OWNER/REPO#N` whose cached Wave UUID Wave no longer has, or whose repository listing under a cached repository UUID holds none of its issues, is looked up again (rechecking the repository UUID, then program-wide); a complete listing under a UUID that the recheck confirms (or that was learned or confirmed within `listing_ttl`) settles that the issue is not in Wave, and a lookup that cannot settle it reports partial with a warning rather than a bare "not found". A found issue records its repository's current UUID. |
| `dwave watch add <ref>... [--note <text>]` | Add one or more issues to the local watchlist |
| `dwave watch rm <ref>...` | Remove one or more issues from the watchlist |
| `dwave watch list` | List watched issues and their notes |
| `dwave watch check [--github]` | Refresh watched issues and report changes since the last snapshot (`--github` checks 100 issues per request) |
| `dwave watch log [<ref>] [--since <dur>]` | Show snapshot and change history (default `--since 7d`) |
| `dwave watch list --applied` | List watched issues marked with whether you applied to each (see [Your Applications](#your-applications)) |
| `dwave applied [--user <login>] [--since <dur\|date>\|--wave <N\|current>]` | List applications with estimated slot usage, assignments, points and Wave record times |
| `dwave applied --wave current --changes [--github]` | Compare assignments, slot usage and optionally linked PRs |
| `dwave applied --wave <N> --reconcile` | Check reported awards and outstanding work |
| `dwave preset list` | List built-in and saved filter presets with estimated costs |
| `dwave preset save <name> [filters]` | Save a custom filter preset in `config.toml` |
| `dwave preset rm <name>` | Delete a custom preset or hide a built-in preset |
| `dwave cache doctor` | Inspect the existing cache read-only, before any setup or migration |
| `dwave cache rebuild --to <path>` | Recover readable data into a new database and validate it |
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
| `--max-requests <n>` | Override the per-invocation HTTP request cap (`>= 1`, includes retries and GitHub calls). An explicit value is a strict cap; without it, a first full sync larger than the default budget raises it by itself (see Scoped sync) |

To isolate a run (a scratch cache, CI, or an agent sandbox), set `--db` / `DWAVE_DB` and `--config` / `DWAVE_CONFIG` to scratch paths; there is no need to override `HOME`.

**Waves.** The `dwave waves` table has the columns `WAVE`, `STATUS`, `BUDGET`, `START`, `END`, and `WHEN`. `START` and `END` are in the machine's local time zone as `YYYY-MM-DD Ddd HH:MM ±HH:MM` (each date carries its own offset, so rows on either side of a daylight-saving change can differ). `WHEN` says where now falls: `starts in …`, `ends in …`, `started … ago`, or `ended … ago` (rounded down to `Nd Hh`, `Hh Mm`, `Mm`, or `<1m`), or `-` when neither date is known. A footer names the current local offset. `--json` and `--ndjson` keep Wave's raw UTC `startDate` and `endDate`. When no wave is active, `waves --current` prints `No matching waves`.

Between rounds, use `dwave waves --next` to see the earliest future start. It includes ties, skips ended or cancelled waves and invalid dates, and accepts a missing end date. Use `dwave waves --number 12` to look up a positive wave number regardless of status. Choose one selector at a time. All three use the same cached schedule. They leave `issues` and `repos` scoped to the selected program, so a preview list can change before the wave opens.

### Filtering, Presets, and Query Modes

`dwave issues` and `dwave sync` support `--preset <name>` / `--scope <preset>` plus explicit filter flags. Explicit flags override preset fields; repeating `--repo` or `--label` replaces the preset's corresponding list. `issues` also accepts `--sort updated|points|weighted|created` (default `updated`, descending; ties fall back to the other timestamp, then repository name, issue number, and Wave ID, and issues without points sort last under `points`; a passthrough page listing keeps Wave's order), `--limit <n>` (default `20`), `--page <n>` (default `1`), `--group-by repo`, `--all`, `--new-since-last`, `--github`, `--full`, and `--explain`.

**Server-pushed vs. local filters:**

- **Server-pushed** (evaluated remotely and re-checked locally): `--state <state|all>` (default `open`), `--never-applied` / `--has-applications`, `--has-pr` / `--no-pr`, and a single `--repo <OWNER/REPO>`. On a cold cache, a single `--repo` usually costs one extra request to resolve its Wave repository UUID (cached afterwards, and skipped if `dwave repos` or a cached Wave issue of the repository already supplied it). Wave's repository search is fuzzy and can miss a repository that is in the program, so a miss proves nothing: `dwave` then looks for one of the repository's Wave issues, which carries its UUID, with a Wave issue search for the repository's name (1–2 requests, matched exactly by repository and program) and then the first page of the program's issues (1 request). A repository is an error that points to `dwave repos --search` only when a complete `dwave repos` catalogue of the program, cached within `listing_ttl` (and not under `--fresh`), lacks it. A repository neither resolved nor proven absent is not listed (scanning the whole program instead would cost hundreds of requests): the result is empty and partial (`meta.partial`, inexact total), with a warning that says why and how to record the UUID (`dwave issue show OWNER/REPO#N`, or `dwave repos`, which reads the whole catalogue). When a repository-scoped listing holds none of the repository's issues and its cached UUID was not confirmed within `listing_ttl`, the UUID is rechecked (the same lookups) at most once per `listing_ttl`: a changed UUID is replaced and the repository listed again, and one that cannot be confirmed makes the empty result partial with a warning that names `dwave issue show OWNER/REPO#N` (a found issue records its repository's current UUID). Later runs within `listing_ttl` do not repeat that recheck: they serve the empty result as the best evidence, not partial, with a warning that says so. `--offline` never resolves remotely. `--explain` resolves the UUID only when it has to measure a scope of unknown size (see below), and for a repository it can neither resolve nor prove absent it measures nothing and carries the run's warning instead; otherwise, and always with `--offline`, it shows the program-wide plan until the UUID is cached, so run `dwave repos --search` first to see the narrowed plan.
- **Local-only** (require syncing the matching remote scope first): `--pending <N|N..=M|..=M|N..>`, `--assigned` / `--unassigned` (`--unassigned` also narrows the synced scope to issues with no Wave applicant assigned; the local check also counts GitHub assignees), `--min-points <n>`, `--max-points <n>`, repeatable `--label <name>` (AND), multiple different `--repo <OWNER/REPO>` values (OR over the program-wide scope, so expensive; run one `--repo` at a time for cheap queries), `--updated-since <dur>`, and `--sort points|weighted|created`.

**Weighted ranking.** `dwave issues --preset unassigned --sort weighted` orders candidates by `points × pointsMultiplier`, rounded once per issue. For example, 150 points at 4× ranks above 200 points at 2×. A missing multiplier defaults to 1. Unknown points sort last. This view adds `WEIGHTED` beside `POINTS` and `dwave_weighted_points` (an integer or `null`) to each issue in JSON and NDJSON. `--min-points` and `--max-points` always compare the original score, including fractional values, against inclusive bounds. Use `--github` to verify availability.

**Title search.** `issues --search TEXT` matches a case-insensitive, literal substring of the issue title. For example, `--search Card` matches `ProposalCard`. Use a single `--repo OWNER/REPO` to keep the scan small. Searches share cached listings across keywords. A complete program-wide search with `--all` can exceed the default request budget, so use `--explain` to inspect its cost.

**Execution modes (inspect with `--explain`, described below):**

- **Passthrough**: When every active filter and sort is server-pushable (and `--full`, `--new-since-last`, `--group-by`, `--all`, and a verifying `--github` are not set), `dwave` fetches only enough pages to satisfy `--limit` and `--page`. A paged program-wide title search scans issues in update order until it confirms a match on the next page, exhausts the scope, or reaches its request budget. After a budget stop, repeat the query to continue from the saved cursor. For a paged program-wide search, `--fresh` restarts at the newest issues.
- **Scoped sync**: For repository title searches, whole-set queries, and filters or sorts that require a synced listing, `dwave` syncs the narrowest remote scope into SQLite. Subsequent runs within `listing_ttl` make zero requests; afterwards they run incremental `updatedAt` syncs with an overlap window (`overlap`) and an automatic full resync every `full_interval` (24h) when the estimated page count fits the remaining budget. If the budget runs out mid-sync, `dwave` saves the cursor, marks `meta.partial = true`, and warns `request budget reached; rerun to continue from the cached cursor`: rerunning the same command (without `--fresh`) continues where it stopped. When a scope's first full sync does not fit the remaining budget and you did not pass `--max-requests`, the run raises its own budget to the measured size plus 5% for retries (rounded up to a multiple of ten, at most 400 requests) and says so in a warning, such as `raised it to 170 for this run (pass --max-requests to cap it)`; resuming an interrupted full sync raises it the same way for the pages left, and 400 bounds the whole invocation however many syncs it runs; a full `dwave sync --scope unassigned` of the whole program then needs no flag. An explicit `--max-requests` stays a strict cap: if the sync does not fit it (or needs more than 400 requests), the error suggests a concrete value: rerun once with `--max-requests N` (later runs sync incrementally), or narrow with `--repo OWNER/REPO`. A full sync (or page listing) that reaches Wave's last page with fewer distinct issues than Wave counts, for example because issues moved between pages during the sync, is never reported as complete: the listing stays `meta.partial = true` with `page.total_exact: false` and the warning `Wave counts N issues in this scope but its last full sync listed M …`, `--new-since-last` defers discovery, the issues the earlier sync held are not marked gone, and a full sync after `listing_ttl` retries it when it fits the budget (or pass `--full`). Rows of other programs that Wave serves in the scope count toward its total. When two full syncs in a row end short by the same number of issues, Wave's count evidently exceeds what it serves: the second is taken as complete (not partial, discovery resumes) with the warning `Wave counts N issues in this scope but its last two full syncs both listed only M …`. Overlapping runs in separate processes take an advisory scope lock and fall back to cached results with a warning rather than fetching twice.

**Explaining a query (`--explain` on `issues` and `sync`).** The plan lists the mode, the `remote` query, the `local` filters applied to cached rows, the scope's size, whether the cache is fresh, what the next run would fetch and what that costs, and the request budget. Size and cost are reported separately:

- `Full sync size: N pages (M issues in scope)` is what a complete sync of the scope takes (`Uncached fetch size: N pages` for a passthrough listing), whatever the cache holds.
- `Next run:` is what the next run would actually spend: `0 requests (cache is fresh)`, a page or two for an incremental sync, or a full sync plus any program record, `--repo` lookup, and size probe it still needs. When a first full sync will not fit the budget, it adds `more than the request budget, so the run raises it to S (--max-requests caps it)`, or with an explicit `--max-requests` (or above the 400-request ceiling) `exceeds the request budget, rerun with --max-requests S`.
- `Measured with: N requests (stored for the next run: …)` appears only when the explain itself made requests.

Before spending a request, `--explain` uses what the cache already knows: the scope's own stored probe, the exact total of a cached page listing with the same filters, or an upper bound (`at most`) from a broader cached scope. A scoped sync whose next run is a full sync of unknown (or only bounded) size is then measured with one `limit=1` probe request, plus the program record if it was never cached and usually one repository lookup for a single `--repo` whose UUID is unknown. These requests count against `--max-requests` and are stored, so a run within `listing_ttl` does not repeat them and the measurement costs nothing extra overall; a probe that finds a never-synced scope empty has already synced it. Passthrough listings and scopes of known size are never probed, and `--offline --explain` never makes a request (an unmeasured scope then shows `Full sync size: unknown`). For example, all open Stellar issues take about 81 pages: a cold `dwave issues --state open --sort points --explain` spends 2 requests (program record and probe) and says the run raises its budget to 90 (with an explicit `--max-requests 50` it suggests `--max-requests 90` instead), after which the run spends 81 requests. If a real run hits the same limit, its error reads `scope needs about N page requests …; rerun once with --max-requests S`, and the rerun does not probe again within `listing_ttl`.

With `issues --github --explain`, the plan adds a `GitHub check:` line computed from the cache, such as `at most 1 request (39 issues to check, 0 of them cached; 100 issues per request)`. Without a token, positive request counts are estimates (`bound: "about"`). A missing issue or a resumed check can take just one request, while a long timeline can take several. It never calls GitHub, and when the matching issues are not cached yet it says so instead of counting them. If the Wave and GitHub requests together exceed the budget, the line suggests a `--max-requests` value.

**Built-in presets (`dwave preset list`):**

| Preset | Filter | Cost on a fresh cache (program-wide) | Notes |
|---|---|---|---|
| `untouched` | `state=open`, `--never-applied`, `--no-pr` | 1 page (passthrough); ~38 pages when synced (`--new-since-last`, `--full`, `--sort points\|weighted\|created`, `--github`) | Open issues with no Wave PR link |
| `open-pending-0` | `state=open`, `--pending 0`, `--unassigned`, `--no-pr` | ~25 pages | Same results as `unassigned` in practice (see below) |
| `unassigned` | `state=open`, `--unassigned`, `--no-pr` | ~25 pages | Open unassigned issues with no Wave PR link |
| `high-value` | `state=open`, `--unassigned`, `--min-points <high_value_min_points>` | ~32 pages | Fits the default budget of 50 requests. Default threshold is `200`, the official High tier (configurable via `dwave config set high_value_min_points <n>`) |
| `repo` | `state=open` | repository-dependent | Requires at least one `--repo OWNER/REPO` |

Page counts are rough figures for the Stellar program (about 930 repositories and 8,000 open issues, 100 issues per page) and grow with the program. Adding a single `--repo OWNER/REPO` makes any preset cheap (about 2–3 requests on a fresh cache). Later runs within `listing_ttl` are free, and incremental syncs usually take a few requests.

- **Wave application counts can be incomplete.** Pending counts can stay at zero, so `--pending`, `--never-applied` / `--has-applications`, and `open-pending-0` cannot tell whether anyone has applied. Add `--github` to see who applied through Drips: Drips posts an application comment on the GitHub issue from the applicant's account, and dwave reads those comments (see [GitHub Cross-Checking](#github-cross-checking--caveats)). Check the issue on Wave before applying.
- **Wave PR status lags GitHub.** In a sample of 238 untouched issues, about 4–6% already had an open GitHub PR that closes them (mostly days to two weeks old), because a new PR does not refresh the Wave issue. `issues` queries that filter on no PR (`--no-pr`, `untouched`, `unassigned`, `open-pending-0`) without `--github` add a warning when they list results (on `stderr`, or in `meta.warnings` with `--json`). Add `--github` to these queries to list only the issues GitHub confirms are still available (see [GitHub Cross-Checking](#github-cross-checking--caveats)).

When saving a preset with `dwave preset save`, omitted `--state` defaults to `open`; pass `--state all` to match any state.

**Discover a repo, then narrow:**

```sh
dwave repos --search wallet --language Rust        # fuzzy over repo names; caches repo UUIDs
dwave issues --repo owner/name --preset high-value  # ~2-3 requests instead of ~34
dwave issue show 'owner/name#123' --github         # confirm it is still available on GitHub
dwave watch add 'owner/name#123'                   # track one issue, or poll the repo:
dwave issues --repo owner/name --preset untouched --new-since-last
```

`dwave repos` shows one row per repository with these columns (`-` means unknown, `0` a known zero; the `REPO` column widens to the longest name and is never truncated):

| Column | Meaning |
|---|---|
| `ALL OPEN` | Wave's own count of the repository's open issues (`issueCount`), including assigned issues and issues that already have a PR |
| `AVAILABLE` | Open issues with no assignee and no Wave PR link, counted from the cached `unassigned` scope; `-` until that scope is completely synced |
| `WEIGHTED PTS` | Points of those available issues times the repository's multiplier |
| `POINTS LEFT` | The repository's remaining points budget (`pointsRemaining`). It only limits the maintainers adding new issues to the program; issues already listed still pay their full points |
| `MULT` | The repository's points multiplier |

**Issue farms:** once the `unassigned` scope is synced, a repository whose available issues look templated gets a `^ FARM` line under its row, for example `^ FARM  90/90 by some-author (100%) · 88/90 similar titles (98%), e.g. "Pin parse_amount boundary behaviour"`. A farm has at least 10 available issues, and one author (`gitHubAuthorLogin`) filed at least 80% of them or at least 50% share one title template. Titles are compared after lowercasing and replacing numbers, code identifiers (`snake_case`, `camelCase`, paths, calls) and backtick- or double-quoted spans with one placeholder; a title joins a cluster when its first 12 tokens have a Jaccard similarity of at least 0.6 with the cluster's first title. It is computed locally from the cached scope and costs no requests. `--hide-farms` leaves farms out before sorting and paging (with a warning, and no effect, while the scope is not synced).

`AVAILABLE` and `WEIGHTED PTS` are Wave-based and not verified against GitHub. They rely on Wave's PR flag, which can lag GitHub (see **Wave PR status lags GitHub** above), so they can include issues that already have an open PR or an assignee on GitHub. For GitHub-verified counts per repository, run `dwave issues --preset unassigned --group-by repo --github` (add `--repo OWNER/REPO` to keep it cheap).

`dwave repos` fetches every repository matching the program, `--search`, and `--language` (one request per 100 repositories, plus the program record when it is not cached: about 11 requests for Stellar's ~930 repositories on a cold cache), sorts that whole set locally, and then pages it. `--sort issues|stars|forks|available|weighted` orders by `ALL OPEN`, stars, forks, `AVAILABLE`, or `WEIGHTED PTS`, all descending (ties fall back to the other availability column for `available` and `weighted`, then `ALL OPEN`, then the name). Without `--sort`, the order is `issues`, except with `--search`: Wave's search is a loose fuzzy match over names and descriptions with no relevance order, so `dwave` ranks every match locally by how closely the repository name matches the text (case-insensitive): the full `owner/name` equal to it, then the bare name equal to it, then either starting with it, then the full name containing every word of it, then everything else Wave matched. Within a tier, `ALL OPEN` then the name decide. Use `dwave repos --search <name>` to find a repository's exact name for `issues --repo`. Because Wave's search misses some repositories, an empty search result is not an exact zero (`page.total_exact: false`) and comes with a warning naming `dwave issues --repo OWNER/REPO`, which resolves such a repository through its issues; `--search` with an explicit `--sort` orders every match by that key instead. `--limit` sets the page size (1–100) and `--page N` continues exactly where page N-1 stopped; the footer and the JSON `page` object (`total` repositories sorted, `pages`, `next_page`) say which `--page` to request next. The catalogue is cached for `listing_ttl` per program, search, and language set, so changing `--sort`, `--limit`, or `--page` afterwards costs 0 requests.

`--sort issues`, `stars`, and `forks` never request issues: they read `AVAILABLE` and `WEIGHTED PTS` from the cache, and when those counts are older than `listing_ttl` they still show them with an "as of" warning. Fill or refresh them with `dwave sync --scope unassigned` (the same scope as `dwave sync --unassigned --no-pr`; about 26 requests on a cold Stellar cache, incremental afterwards). `--sort available` and `--sort weighted` sync that scope themselves first (about 37 requests in all on a cold Stellar cache, within the default budget of 50; at most one program request, `--fresh` included); if the default budget cannot cover the first sync, the run raises it as a scoped sync does (an explicit `--max-requests` that is too small fails with a suggestion instead, and the catalogue stays cached). If the budget runs out partway through the catalogue, the result is marked partial with a warning saying how many repositories were listed and sorted; rerun without `--fresh` to continue from the next upstream page. A listing that stays short of Wave's own repository count, or whose pages keep repeating, is never cached as complete: it stays partial with a warning and `page.total_exact: false`. `repos` supports `--json` / `--ndjson`, `--fresh` refetches the catalogue, and `--offline` serves the cached one (an unfinished one as partial).

The size of the complete catalogue determines the issue sync. With zero matches, `repos` skips it. With one identified repository, `repos --sort available` and `repos --sort weighted` reuse a compatible complete cache or sync just that repository. A page size of one still ranks all matching repositories. For multiple matches, plan for the program-wide cost above.

When you drill into one repository, a compatible full program scan that started after the repository's last observation can supply newer results. An unfinished scan cannot replace a complete repository snapshot. Use `issues --repo OWNER/REPO --full` to request a full sync of that repository.

**Repository merge health (`--health`, `--sort merge-speed`).** `dwave repos --health` adds GitHub merge health to the repositories on the listed page, never to the whole catalogue. For each repository, one GitHub GraphQL query reads the 60 most recently updated merged pull requests, the 40 most recently updated closed (unmerged) ones, and the open count. Up to 20 repositories share one request, so a page of 100 costs at most 5 requests. Over the 30 days before the health's `as_of` it derives:

| Column | Meaning |
|---|---|
| `MERGED 30D` | Pull requests merged in the window; `60+` when the 60-PR sample is full and still inside the window, so more may have merged |
| `MEDIAN`, `P75` | Hours from PR creation to merge (median, and nearest-rank 75th percentile), shown in days from 48 hours |
| `AUTHORS` | Distinct authors of those merged PRs, leaving out the repository owner's login, bots (`Bot` accounts and `[bot]` logins), and deleted accounts. For an organization-owned repository, members count as outside authors. |
| `CLOSED` | `closed_unmerged / (merged + closed_unmerged)` in the window (closed PRs come from a 40-PR sample) |
| `OPEN PRS` | Open pull requests now |
| `LAST MERGE` | Days since the latest merge in the sample |
| `HEALTHY` | `yes` when the median merge is at most 12 hours (48 hours for Rust and Go, by GitHub's primary language), there are at least 8 outside authors, the last merge is within 10 days, and the repository is not archived; `no` otherwise (any unknown value fails), `archived`, or `-` when health is unknown |

Health needs a GitHub token (`GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth login`): without one `dwave` makes no GitHub request, warns, and shows only cached health. Each repository's health is cached for `health_ttl` (default `12h`); `--offline` reads the cache (warning `using stale repository health from …` past the TTL), and `--fresh` refetches it with the catalogue. GitHub requests count against `--max-requests` after the catalogue's own requests. When the budget runs out, the rest falls back to expired cache entries or `null`, and the result is partial with a warning; rerun to continue. A repository GitHub cannot find (renamed, deleted, or private) has `null` health and a warning, and is not asked about again within the TTL.

`--sort merge-speed` ranks by median merge time, fastest first; unknown medians come last, and ties go to more merged PRs, then `ALL OPEN`, then the name. Ranking needs the health of every repository it orders, so it ranks a bounded candidate set rather than the catalogue: the first `--candidates N` repositories (default `30`, at most `100`) in the `--candidates-by` order (`issues`, `stars`, `forks`, `available`, or `weighted`; default `issues`, or name match with `--search`). `--limit` and `--page` then page the ranked candidates, and the footer and `meta.health_check.candidates` state the bound. When more repositories match than were ranked, a warning says so. Narrow the set with `--search` or `--language`, or rank candidates by available issues:

```sh
dwave repos --health                                              # health of the 20 repositories on page 1 (at most 1 request)
dwave repos --sort merge-speed --language Rust --candidates 60    # fastest-merging Rust repositories (at most 3 requests)
dwave repos --sort merge-speed --candidates-by available          # top 30 by available issues (syncs that scope first, see above)
dwave --json repos --sort merge-speed --candidates 100 | jq '.data[] | select(.dwave_health.healthy)'
```

The thresholds are fixed reference values. To apply your own, filter the JSON fields, for example `jq '.data[] | select(.dwave_health.median_merge_hours <= 24 and .dwave_health.outside_authors >= 5)'`.

**Roll up issues per repository:** `--group-by repo` counts the whole matching set rather than one page, so it always runs as a scoped sync on the same cache scope as `dwave sync --scope <preset>`. Sync once (the `unassigned` scope takes about 26 requests for Stellar, within the default budget of 50), then roll up and drill in for free while the cache is fresh:

```sh
dwave issues --preset unassigned --group-by repo --explain  # size, next-run cost, budget; at most 2 requests
dwave sync --scope unassigned                               # ~26 requests on a fresh cache
dwave issues --preset unassigned --group-by repo            # 0 requests: issues, points, weighted points per repo
dwave issues --preset unassigned --group-by repo --sort weighted  # rank by total weighted points
dwave issues --preset unassigned --repo owner/name          # drill into one repository
dwave issues --preset unassigned --group-by repo --github   # GitHub-verified counts: 1 GitHub request per 100 issues
dwave --ndjson issues --preset unassigned --all             # every matching issue, one envelope per line
```

Groups default to issue count, then weighted points, then name. `--sort weighted` ranks by total weighted points, then issue count and name. `--sort points` ranks by total base points, then weighted points and issue count. `--sort updated` or `--sort created` uses the group's newest corresponding timestamp. This costs no extra requests. `--limit` / `--page` page the sorted groups (default: all of them on one page, so `--page` needs `--limit`). `--all` returns every matching issue and cannot be combined with `--limit`, `--page`, or `--group-by`. Neither works with `--new-since-last`. Both work with `--github`: `--all --github` verifies or annotates like any `--github` query, and `--group-by repo --github` needs an availability filter (`--no-pr`, `--unassigned` or a preset with either), `--max-applicants`, or both. If the request budget runs out mid-sync, the results are marked partial with a warning saying how much of the scope is cached; rerun to continue.

### Visible applicant history

```sh
dwave issues --github --max-applicants 0 --unassigned
dwave issues --github --max-applicants 2 --group-by repo --json
```

The inclusive limit counts distinct logins in visible Drips application comments. It works alongside the Wave filters. It says nothing about who is still pending. Add `--unassigned` or `--no-pr` to require availability too. The limit is applied before paging and grouping. Each limit has its own `--new-since-last` queue.

JSON and NDJSON include `github.applications` on checked issues, with `count`, `applicants`, `first_at` when known, `latest_at` and an optional `truncated` flag. Missing, legacy or incomplete history cannot prove a match, even for zero. Online checks refresh legacy projections. Unless already ruled out, these issues are left out, mark the result partial and stay queued for discovery retry. A visible count above the limit already rules out a match. See `meta.github_check.applicants` for `max`, `requires_available`, `over_limit` and `unknown`. A busy thread may remain incomplete after refresh.

### Your Applications

The Wave API exposes no applications, but Drips posts a comment from your GitHub account (`@you has applied to work on this issue …`) on every issue you apply to. `dwave applied` finds them with a GitHub search (`commenter:LOGIN "has applied to work on this issue" in:comments is:issue`, 1 request per 100 issues, at most 1,000 results), then reads each issue's comments to date the application and to drop issues you only commented on (1 GraphQL request per 100 issues with a token, 1 REST request per issue without one). The login is the GitHub token's (`GET /user`, 1 request, cached); pass `--user LOGIN` to look up someone without a token (unauthenticated search allows 10 searches a minute). Every request counts against `--max-requests`.

- **Columns** include `STATUS`, `REPO#ISSUE`, GitHub `STATE`, `APPLIED (UTC)`, `WAVE ID`, `POINTS`, `MULT`, `WEIGHTED`, `EARNED` and `TITLE`. A dash means unknown or inapplicable. `not in Wave` means Wave has no such issue in the program.
- **Points** come from the existing Wave lookup. For example, 100 base points at 4x show as `100  4x  400`. The weighted estimate uses the same rounding and default multiplier of 1 as `issues --sort weighted`. `EARNED` uses Wave's numeric `pointsEarned` directly, including zero. The Wave applicant must match the requested login. When Wave has no applicant, the login must be the sole GitHub assignee with no conflicting assignee in the Wave record. With `--wave N` or `--wave current`, a conflicting `resolvedInWave` number or ID excludes the award while keeping the application and its status. Without `--wave`, awards from any wave qualify.
- **Totals** show known awards separately from base/weighted estimates for open assigned work and pending applications on unassigned issues, overall and per organization. Closed or completed issues without a known award contribute to neither estimate. Issues assigned to someone else or with ambiguous ownership still count toward the usual application limits where applicable. They contribute no points.
- **Wave details**: an issue whose Wave record is cached costs nothing (whatever its age; `--fresh` refetches it). The rest are looked up by repository: the repository's Wave UUID (cached, or 1 repository search, which also caches the UUIDs of the other repositories it lists), then pages of that repository's Wave issues in every state (100 per request) until each wanted issue is found, so several applications in one repository share requests (typically 1–2 Wave requests per repository on a cold cache, none afterwards). Found issues are cached. Wave's repository search is fuzzy and can miss a repository that is in the program, so a miss proves nothing: the issues of such a repository, and any its listing cannot settle, are looked up one at a time as `dwave issue show OWNER/REPO#N` does (the GitHub title, 1 request; a Wave search by that title, 1–3 requests, matched by repository and number; then the first page of the program's issues, read at most once per run), and the first one found supplies the repository's UUID, so the rest come from its listing. An issue is `not in Wave` only on definite evidence: a complete listing of its repository's Wave issues lacks it, and that listing showed issues of the repository (so a cached UUID still selects it) and as many issues as Wave counted (for example an issue removed from Wave), or the program's issues all fit on one page that lacks it; a listing without Wave's count proves nothing. That evidence is cached for `listing_ttl` (offline, at any age) and takes precedence over an older cached record of the issue, which stays cached for `issue show` and `watch check` (Wave was not asked about its UUID); such evidence cached by earlier builds, which also trusted a repository search miss, is ignored. An issue neither way settles is `error`, with a warning naming `dwave issue show OWNER/REPO#N`. A repository renamed on GitHub since Wave listed it can show as `error`, or as `not in Wave` in a program whose issues fit on one page. The lookup counts against `--max-requests` and stops when it runs out; `--offline` makes none. Rows that could not be filled get a warning with the count, the reason, and the fix (rerun without `--offline`, raise `--max-requests`, or `dwave issue show OWNER/REPO#N`); a spent budget or a failed lookup also makes the result partial.
- **Record age** appears in `WAVE READ (UTC)` and `wave_fetched_at` (UTC timestamp, null without a Wave record). It dates the Wave issue read independently of the GitHub search in `meta.as_of`. `SOURCE` shows the lookup result. If `--fresh` keeps a previous record, `cached/budget` or `cached/error` identifies the failure, `wave_lookup` remains `cached`, and `wave_refresh_fallback` is `skipped_budget` or `error` (otherwise null). The result is partial. The lookup reuses the program ID already read for `--wave`, even under `--fresh`. No extra requests are needed for timestamps, points or slot estimates.
- **Status** keeps the original counts for scripts. `assigned` includes closed issues assigned to you on GitHub or Wave. `pending` includes all other open issues, even those assigned to other people. The remaining issues are `closed`.
- **Slot usage** comes from `SLOT` and `REASON` (`counts_toward_limit` and `slot_reason` in JSON and NDJSON). `waiting` indicates an application still awaiting assignment. The two flags are true, false or null (`?` in the slot column). Waiting applications and your unfinished assignments use slots unless released. [Assignment to another contributor](https://docs.drips.network/wave/maintainers/participating-in-a-wave/) makes your application inactive even if `excludedFromPendingApplicationLimit` is false. Closed, completed, settled, cancelled or explicitly excluded issues use no slots. Conflicting assignments, missing release data and unconfirmed applications can leave occupancy unknown. Public records may miss withdrawals and rejections. Check the [Drips application limits dashboard](https://docs.drips.network/wave/contributors/solving-issues-and-earning-rewards/#application-limits) for authoritative usage.
- **Estimates** in `meta.applications.slots` include `limit` (15), `occupied`, its `waiting` and `assigned` components, `unknown`, `remaining` and `scope` (`active_wave`, `other_wave`, `since` or `all`). For example, five waiting plus six unreleased assignments use 11 slots, leaving about four. Only a complete active `--wave current` or `--wave N` with no unknown occupancy yields a remaining estimate. Other selections report visible rows and null remaining capacity. A missing comment date keeps a possible match in the window with a warning unless the issue was last updated before the window.
- **Coverage** depends on the selected program and cached search. A definite `not_in_wave` row stays in the application list without using a slot or counting toward the organization cap. A cache miss leaves program membership uncertain. An offline search from before the selected wave began yields a partial result with unknown remaining capacity, even when the cached search contains no applications.
- **Incomplete reads** preserve usable records. If `--fresh` fails while loading the program or schedule, a cached schedule can still select the wave. The rest of that run uses only cached data and reports the failure. An unconfirmed search hit stays visible but contributes no pending point estimate.
- **Organization limits** apply to a single wave. Only `--wave` checks the 15-slot estimate and the cumulative four assignments per organization, warning at or above either limit. `WAVE CAP` uses `orgs[].wave_assigned`, which includes finished and released assignments supported by the selected applications. The program schedule defines the application date window. `--since` can span waves and never applies the organization cap.
- **Caching**: the search, the token's login, and comment reads that found no application are cached for `github_ttl` (offline, an older read that found no application is treated as unknown, so the search hit stays listed as an application without a date); a found application is kept until `--fresh` or `cache prune`. The login is cached per token, under a fingerprint (the first 16 hex digits of the token's SHA-256; the token itself is never stored), so switching `GITHUB_TOKEN`, `GH_TOKEN`, or the `gh auth` account takes effect on the next run (1 request to learn the new login, none when switching back). Offline, a token whose login was never learned is an error naming the fix (run once online, or pass `--user LOGIN`), rather than using another account's login; with no token at all, the last login learned serves, as before. A login cached by an older version, without a fingerprint, is used offline and checked again on the next online run. `--offline` reads the cache only (stale searches add a warning), and `--fresh` searches again. GitHub search lags new comments by a few minutes.
- **JSON and NDJSON** records contain `repo`, `number`, `org`, `title`, `state`, `assignees`, `url`, `updated_at`, `applied_at`, `status`, `wave_id`, `points` (base), `points_multiplier`, `weighted_points`, `points_earned`, `points_bucket` and `wave_lookup`. The bucket identifies which total includes the row (`earned`, `assigned`, `pending` or `null`). `wave_lookup` reports `cached`, `fetched`, `not_in_wave` (definite absence), `skipped_offline`, `skipped_budget` or `error`. Missing Wave details yield null fields. A warning explains skipped or failed lookups.
- **Metadata** under `meta.applications` includes `login`, `applications`, `pending`, `assigned`, `closed`, `pending_limit`, `org_assigned_limit`, `orgs` (counts by `org`), `window` (`since` and `until`, or `null`) and counts by `wave_lookup` outcome. Both `meta.applications.points` and each `orgs[].points` contain `earned` and two estimates, `assigned` and `pending`, each with `points` and `weighted_points`. A total with no known values is `null`. NDJSON repeats this summary on each line.

`issues --exclude-applied` leaves out the issues you applied to (it needs a GitHub token for your login). It is a local filter applied after the listing, so it never changes the Wave query or its cache scope, and `preset save NAME --exclude-applied` stores it in a preset (`sync` ignores it). The known applications come from the cached search (refreshed after `github_ttl`). A page reads past its end by the number of known applications, so it still fills. Because search lags, the listed issues' own comments are then read (1 GraphQL request per 100 listed issues with a token; with `--github`, the applicants that check already read settle an issue without a request), and an issue that shows your application is left out too, with a warning that the page holds fewer rows; `--group-by` reads no comments. A search hit whose comments were read and showed no application of yours (you only commented, while someone else applied) stays listed only while that read is younger than `github_ttl` and `--fresh` is not given; an older read is repeated before the listing (1 GraphQL request per 100 such issues with a token, within `--max-requests`), and where it is not repeated (`--offline`, `--group-by`, or the budget ran out) the search hit counts as an application and is left out, with a warning, so an issue you applied to after commenting is never listed as a candidate. `meta.applied_check` reports `{"login", "applications", "excluded", "confirmed", "unconfirmed", "rechecked", "assumed_applied", "as_of", "complete"}`: rows left out by the search, rows left out after reading comments, listed rows whose comments could not be read, search hits whose old read was repeated this run, and search hits counted as applications because their old read was not repeated (an `unconfirmed` row makes the result partial; `assumed_applied` alone does not, since the search already lists the issue as applied; with `--new-since-last` those rows are still delivered, so the exit code stays `10`). Human output ends with `Applied: N issue(s) you applied to left out …`. With `--explain`, `next_run.applied` (`{"requests", "bound", "identity", "search", "comments", "cached", "authenticated", "login_known"}`; `login_known` is whether the login is cached, so no token is needed to find it) and an `Applied check:` line state these GitHub requests without making any. `--offline` uses the cached applications and comment reads.

`watch list --applied` adds `applied` (`true`, `false`, or `null` when unknown), `applied_at`, and `applied_basis` to each watched issue, from the search and the issue's comments, and marks human rows `[applied YYYY-MM-DD]`, `[not applied]`, or `[applied: unknown]`. `applied_basis` says what settled the mark: `comments` (the issue's comments were read), `search` (the search lists it but its comments were not read), `unknown`, or `no_github_reference` (the watched issue's Wave record, and so its GitHub reference, is not cached; a warning names `dwave issue show ID` to fill it in, and the result is partial).

### Application changes

```sh
dwave applied --wave current --changes
dwave applied --wave 3 --changes --user example-user --ndjson
```

The first complete check saves a local baseline per program, resolved wave number and case-insensitive GitHub login, independently of the watchlist. Repeat to compare. The check respects `github_ttl` for search and `issue_ttl` for Wave evidence. Assignment comparisons require consistent GitHub and Wave assignees. A newer cached GitHub issue status can flag a conflict even without opting into PR requests. A disagreement or an expired offline observation leaves the last reliable comparison intact. Use `--fresh` to request a new read. Missing results, stale fallbacks and conflicting or unknown ownership cannot establish a withdrawal, rejection or freed slot. Partial checks retain earlier reliable evidence and can still show confirmed changes.

`data` contains events instead of the full list. `assigned_to_you`, `assigned_elsewhere` and `unassigned` can occur even if slot usage stays the same. `first_observed_occupied` identifies a newly observed waiting application using a slot. Search may lag, so this event cannot date the application. `slot_occupied` and `slot_released` compare known slot estimates. Each includes `repo`, `number`, `url`, `slot_reason`, `from` and `to`. `remaining_changed` compares known active-wave totals with `from` and `to`. Check `meta.applications.changes` for `wave_number`, `seeded` and `complete`. NDJSON emits one envelope per event or one empty array envelope when there are none.

If a previous application disappears, remaining capacity becomes unknown. Retry with `--fresh` to refresh search and Wave evidence. If a gap persists, keep the old file and use a new `--db` path for an independent baseline. An older cache can lack explicit assignee evidence. Refresh it online before relying on changes.

#### Linked pull requests

`dwave applied --wave current --changes --github` also checks PRs using the issue status cache, shared request budget and GitHub batching. The first usable read for each issue records its existing links. A truncated issue does not block comparison on other issues. Later events include `pr_linked`, `pr_relation_changed` and `pr_state_changed`, with the issue's `repo` and `number`, PR `url`, `relation` (closing, mention or unknown), `state`, `from` and `to`. A mention or merge alone cannot confirm resolution or an award. Missing links do not establish removal. See `meta.applications.changes.github` for `checked`, `unknown`, `truncated`, `seeded` and `complete`. Incomplete PR coverage can make the run partial even when slot estimates are known.

### Repository assignment activity

`dwave repos --repo org/project --activity --wave current` accepts a wave number too. It reads the repository's Wave issues across all states and batches up to 100 verified issue numbers per GitHub GraphQL request. Uncached histories require a token. Ordinary repository listings skip these reads. The sample covers issues visible to Wave at listing time. An assignment counts when its event falls on or after the wave start and strictly before its end.

JSON and NDJSON return one object. `assigned_issues` counts distinct issues with assignment events. `last_assignment_at` is the latest such event observed, including reassignments. `carryover_issues` counts issues already assigned at the start. `unassigned_issues` and `reassigned_issues` count issues with a removal and those with a subsequent assignment in the window. Counts can overlap.

`median_seconds` measures time from the first visible in-wave application by anyone to the first assignment in that wave, one sample per issue. It is null without reliable matches. Compare `timing_samples` with `assigned_issues`. Incomplete timelines or comments cannot supply a timing sample. Each query reads up to the latest 100 assignment events and 20 comments per issue. Missing or truncated evidence makes counts provisional.

Check `listed_issues`, `skipped_issues`, `verified_issues`, `observed_issues`, `complete_issues`, `timelines_complete`, `comments_complete`, `cached_issues` and `requests` for coverage and cost. `listing_as_of` dates Wave data, while `oldest_observation_at` and `observed_at` date GitHub observations. Zero observed assignments with incomplete coverage cannot establish inactivity.

### Checking a wave's awards

`dwave applied --wave 3 --reconcile` uses the selected wave's application window and existing points attribution. Each application gets `reconciliation`, `reconciliation_reason`, and available issue and PR evidence (`evidence_url`, `pr_url`). `meta.applications.reconciliation` reports the wave number, counts by category and total confirmed `points_earned` (null if unknown).

- `awarded` includes explicitly recorded zero-point awards.
- `completed_unconfirmed` requires Wave completion evidence and no confirmed award.
- `open` means assigned work still open on both sources.
- `ambiguous` includes pending applications, work assigned to someone else, uncertain attribution, a different resolution wave and closed issues without completion evidence.

A missing award is a reason to check the sources. It establishes neither entitlement nor a deadline. Activity and reconciliation are reports, so a partial result can still exit 0. Read `meta.partial` and `meta.warnings` in JSON or NDJSON.

### Inspecting and recovering the cache

```sh
dwave --db cache.db cache doctor --json
dwave --db cache.db cache rebuild --to recovered.db
dwave --db recovered.db cache doctor
dwave --db recovered.db watch list --offline
```

Doctor returns `status` (`healthy`, `missing`, `inaccessible`, `busy`, `corrupt` or `unsupported`), `schema_version` and `problems`. It never initializes or migrates the source. SQLite reads a consistent snapshot including committed WAL entries and may maintain coordination files. Keep the original database and its sidecars together. Stop writers before switching databases.

Rebuild needs a recognized source and a new filename in an existing directory. Use a private directory under a trusted path because the output may contain personal notes and history. On Unix, rebuild refuses a destination directory writable by the group or others. It copies readable rows, including watches, notes, snapshots, discovery history and application baselines, to the current schema. It checks the result and leaves your configured path unchanged. Review `recovered` counts, `source_issues`, `skipped`, `partial` and `destination` in the single JSON or NDJSON envelope. A partial recovery may omit damaged records or incomplete listing scopes. Keep the source and inspect the recovered file before using it. After a failed write, retry with another new filename.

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

The CLI omits `page.total_exact` when the total is exact. A value of `false` means the count may change. An unfinished title search counts confirmed matches so far and advertises `next_page` only after finding a match on that page. An incomplete scoped sync or `repos` catalogue counts the rows read so far. A passthrough listing can show Wave's reported total even when only a prefix was read. If `meta.partial` is true and `next_page` is null, check the warnings before concluding there are no more matches. With `--group-by repo`, `data` holds one `{"repo", "repo_id", "issues", "points", "weighted_points"}` record per repository and `page` counts repositories.

`dwave repos` records are Wave's program-repository records with added fields. `dwave_available` is `{"issues", "points", "weighted_points", "as_of"}` for the repository's available issues (open, unassigned, no Wave PR link), or `null` while that scope is not completely synced. `page.total` is the number of repositories sorted. `dwave waves` records keep Wave's UTC `startDate` and `endDate`.

`dwave repos` records also carry `dwave_authorship`: `{"issues", "top_author", "top_author_issues", "top_author_share", "authors", "similar_titles", "similar_share", "sample_title", "farm"}` over the same available issues (shares are fractions rounded to 3 decimals; `farm` is the **Issue farms** flag above), or `null` while that scope is not completely synced.

With `--health` or `--sort merge-speed`, `dwave repos` records also gain `dwave_health`, or `null` while health is unknown: `{"as_of", "window_days", "merged_prs", "merged_prs_capped", "median_merge_hours", "p75_merge_hours", "outside_authors", "closed_unmerged_prs", "closed_unmerged_capped", "closed_unmerged_share", "open_prs", "last_merged_at", "primary_language", "archived", "owner", "healthy"}`. Hours have one decimal place, the share three, and `median_merge_hours`, `p75_merge_hours`, `closed_unmerged_share`, and `last_merged_at` are `null` when nothing in the sample supplies them. `healthy` is evaluated when the command runs. `meta.health_check` is `{"repos", "cached", "fetched", "stale", "unavailable", "requests", "batch_size", "authenticated"}` (`authenticated` is `null` when the cache answered everything), plus `candidates: {"order", "limit", "ranked", "matching"}` for `--sort merge-speed`.

With `--explain`, `data` is the plan. `estimated_requests` is the page requests of a full sync of the scope (or of an uncached passthrough listing), not the cost of the next run. Explain-only fields, omitted when they do not apply:

- `estimate_basis`: where the size comes from: `probe` (a stored probe within `listing_ttl` that the next full sync reuses), `scope` (the probe of this scope's last full sync, or an expired one), `listing` (a cached page listing with the same filters), or `upper_bound` (a broader cached scope, so the size is an upper bound).
- `estimated_issues`: the issue total behind the size.
- `next_run`: `{"requests", "bound", "program", "repo_lookup", "probe", "pages"}`, the requests the next run would make in all and by kind; `bound` is `exact`, `about`, `at_most`, `at_least`, or `unknown` (then `requests` and `pages` are `null`).
- `measured`: `{"requests", "program", "repo_lookup", "probe"}`, what this explain itself fetched and stored (`program` and `probe` are booleans).
- `suggested_max_requests`: a `--max-requests` value that lets the next run finish its sync when the current budget does not.
- `auto_max_requests`: the budget the next run raises itself to for a first (or resumed) full sync that does not fit the default one (only without `--max-requests`).
- `next_run.github` (with `--github`): `{"requests", "bound", "issues", "cached", "authenticated", "batch_size"}`, the GitHub requests the run would make (`bound` as above; `issues` is `null` when the matching issues are not cached yet), the issues whose status is already cached, whether a token is available, and the issues per request.

With `--github`, each issue gains `github` and `github_as_of`. `github` is `null` when the check failed (see the warnings) or when there is definitively nothing to check, which `github_missing: true` (omitted otherwise) marks; otherwise it holds `state`, `assignees`, `linked_prs` (the 0.3.1 list built from timeline events alone, excluding PRs since unlinked), and the fields below. Use `prs` to include PRs that appear only in GitHub's list of closing PRs.

- `prs`: `[{"url", "state", "draft", "closes", "claims"}]`, with `state` one of `open`, `closed`, `merged`, or `unknown`, `closes` `true`, `false`, or `null` (unknown), and `claims` true when the PR takes the issue. This field is `null` in older records and when REST confirms an issue is closed or assigned but cannot read its PRs (`truncated: true`).
- `available`: `true`, `false`, or `null` when GitHub did not settle it (the check of this issue is incomplete, see the warnings; never read `null` as available) or for a record stored before availability was derived.
- `taken_by`: `closed`, `assignee`, `closing_pr`, `referencing_pr`, or `null`.
- `truncated` is `true` when GitHub has more than 100 timeline link events or more than 25 closing PRs. Older cache entries at the closing-link limit also have uncertain coverage. `truncated` is also `true` when REST could not read the PRs (`prs: null`). Otherwise the field is omitted.

`issues --github` also adds `meta.github_check` when it checked at least one issue: `filtered` (GitHub decided which rows stay), `scope` (`matching`, `listed`, or `new`), `issues` (handed to the check), `verified`, `taken`, `taken_by` (`{"closed", "assignee", "closing_pr", "referencing_pr"}`), `removed`, `missing` (GitHub definitively has no such issue, see verify mode below), `unverified` (status unknown this time, or not reached by the budget), and `unchecked` (left for later pages); `issues` is always `verified + missing + unverified + unchecked`. In verify mode `page.total` counts confirmed issues, or repositories containing them with `--group-by repo`. For a multi-page discovery queue it includes candidates from other pages.

Always inspect `meta.partial`, `meta.as_of`, and `meta.warnings` before treating results as complete.

### Watch Events

Human watch output shows the last known `OWNER/REPO#N` alongside the Wave ID when available, even after an issue disappears. JSON and NDJSON retain the original IDs and fields. A cached check uses the newer of the watch observation and the shared issue record. Refreshing a listing leaves the watch endpoint's refresh schedule unchanged.

`watch check` refreshes each watched issue via the single-issue endpoint (respecting `issue_ttl`), optionally enriches via GitHub (`--github`), and diffs against the previous snapshot:

- `applications_changed` (`from`, `to`)
- `assigned` (`who`) / `unassigned`
- `assignees_changed` (`from`, `to`)
- `pr_linked` (`url`) / `pr_unlinked` (`url`)
- `state_changed` (`from`, `to`)
- `points_changed` (`from`, `to`)
- `github_changed` (`from`, `to`; compares state, assignees, and `linked_prs`, which every version records, plus each PR's state where both snapshots have `prs`; for a `truncated` status it compares state, assignees, the verdict (becoming unknown is not a change; unknown becoming taken is), the PRs both list, and closing PRs, not the lists themselves, and only state and assignees when its PRs were not read). When GitHub confirms the facts but they leave the verdict open (`available: null`), the snapshot still records them and the run is partial.
- `disappeared` / `reappeared`

The first successful `watch check` for an issue seeds its baseline snapshot without emitting changes. Similarly, `issues --new-since-last` seeds its baseline on the first complete run (returning no items) and delivers newly seen matches on subsequent runs, retaining any matches not yet delivered across pages. Seeding a program-wide scope is heavy: `issues --preset untouched --new-since-last` took about 40 requests (~11 MB) on a fresh cache, then about 3 requests (~0.7 MB) per run afterwards. Add `--repo OWNER/REPO` for a narrow watch that seeds in a few requests, or give the seeding run a larger `--max-requests` if needed.

### Exit Codes & Scheduled Jobs

| Exit Code | Meaning |
|---|---|
| `0` | Success (for `applied --changes`, `watch check` and `issues --new-since-last`: complete check with no changes) |
| `10` | Confirmed changes found (`applied --changes`, `watch check` or `issues --new-since-last`, even when `meta.partial` is `true`) |
| `1` | Runtime error, unhealthy doctor status, partial rebuild, or a partial `applied --changes` / `watch check` / `--new-since-last` run with no confirmed changes |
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
| `github_ttl` | `"30m"` | Cache TTL for each issue's GitHub status (`--github`) |
| `health_ttl` | `"12h"` | Cache TTL for each repository's GitHub merge health (`repos --health`, `--sort merge-speed`) |
| `overlap` | `"10m"` | Lookback overlap for incremental `updatedAt` syncs |
| `full_interval` | `"24h"` | Interval for automatic full resyncs when within request budget |
| `max_requests` | `50` | Default per-invocation HTTP request budget |
| `wave_rate` | `2.0` | Token-bucket rate limit (requests/sec) for `wave-api.drips.network` |
| `wave_burst` | `4` | Token-bucket burst size for `wave-api.drips.network` |
| `high_value_min_points` | `200` | Minimum points used by the built-in `high-value` preset |
| `hidden_presets` | `[]` | Built-in preset names hidden by `dwave preset rm` |

### GitHub Cross-Checking & Caveats

- **Token resolution**: When a GitHub API request is needed, `dwave` uses the first nonempty value from `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth token --hostname github.com` (so `gh auth login` is enough).
- **Cost**: With a token, `--github` checks up to 100 issues in one GraphQL request. Without one it falls back to the REST API (`/repos/{owner}/{repo}/issues/{n}` and `/timeline`, with `ETag` / `304 Not Modified`), typically using 2 requests per uncached issue, and warns `GitHub is unauthenticated (60 requests/hour)` with a hint that a token makes checks about 100 times cheaper. Every GitHub request counts against `--max-requests`. `issues --github`, `issue show --github`, and `watch check --github` share the same batched check. A rejected token (HTTP 401), another refusal, a rate limit, or an unreachable GitHub stops the check after that request with one warning naming the cause, such as ``GitHub rejected the token (HTTP 401); check GITHUB_TOKEN/GH_TOKEN or run `gh auth login`…``; a rejected token does not fall back to the REST API. The check reports the cause once even if the cache answers every issue. A separate warning identifies the fallback to cached statuses, and `github_as_of` gives the age of each result.
- **Caching**: Each issue's GitHub status is cached in SQLite for `github_ttl` (default `30m`). `--offline` never contacts GitHub and uses the cache, warning `using stale GitHub cache from …` past the TTL; `--fresh` refetches. Fresh issue data takes precedence over the cache. A closed or assigned issue is taken even if its PRs could not be read. An issue that GitHub returned cannot be counted as missing. A newer inconclusive observation supersedes an earlier verdict, including when a timeline read stops partway through.
- **Availability rule**: An issue is available when GitHub shows it open, with no assignee, and with no claiming PR. A PR claims the issue while it is open (draft or not) and either closes it (closing keyword or manual link) or is in the issue's own repository and mentions it (unlinking a manually linked PR removes the link, not its mention). Closed and merged PRs, and open PRs in other repositories that only mention the issue, do not claim it. When several reasons apply, `taken_by` reports the first of closed, assignee, closing PR, referencing PR.
- **Drips applicants**: When someone applies through Drips, Drips posts a comment saying they have applied to work on the issue, from the applicant's own GitHub account. The check counts these comments (case-insensitive, ignoring Markdown emphasis, quoted `>` lines, bots, and deleted accounts) and reports them in `github.applications`: `count` (distinct applicants), `applicants` (logins, earliest first), `first_at` when known, `latest_at`, and `truncated: true` for incomplete history. With a token, the GraphQL check reads the last 20 comments of each issue in the same request; without one, the REST fallback reads every comment from the timeline it already fetches, at no extra request. Applicants never make an issue taken, since others can still apply, so they do not change `available`. `github.applications` is absent when the comments were not read, including statuses cached by older versions until they expire (`github_ttl`); an empty `count: 0` means none were found.
- **Wave drift**: Each checked row gets `github_drift`, the ways GitHub disagrees with the Wave record: `assignee` (Wave shows no assignee and no assigned applicant, GitHub an assignee), `pr` (no Wave PR link, but an open PR claims the issue), `closed` (open on Wave, closed on GitHub), and `applications` (Wave shows the issue open and unassigned with no pending applications, GitHub shows application comments). It is `[]` when they agree and absent when the check read nothing. `meta.github_check.drift` counts the checked issues with any disagreement, including taken issues that verify mode left out, and `meta.github_check.drift_by` counts them per reason.
- **Limits**: The check reads the first 20 assignees, the first 25 closing PRs, and the last 100 cross-reference and link events of each issue. The REST fallback cannot tell whether a mention closes the issue (`closes: null`), so an otherwise free issue that an open PR in another repository mentions is reported as unknown, not available: `available: null`, a partial result, and a warning that a token is needed to tell. An otherwise free issue with more than 100 link events or more than 25 closing PRs is unknown too (`truncated: true`). GitHub timeline signals and visibility depend on token permissions.
- **Verify mode vs. annotate mode**: When `issues --github` has an availability filter (`--no-pr` and/or `--unassigned`, or a preset with either such as `unassigned` or `untouched`, with the default `--state open` and without `--has-pr` or `--assigned`), GitHub decides: `dwave` reads the whole matching set (synced like `dwave sync`), checks it, and lists only the issues GitHub confirms are available. Taken issues are left out; issues GitHub could not check are left out too and make the result partial, with a warning such as `GitHub verified N of M matching issues; the K it could not check are not listed: the request budget ran out, so rerun to continue (checked issues stay cached) or raise --max-requests`. An exact total requires a complete Wave listing and a check of every candidate (`meta.github_check.unverified` and `unchecked` both zero). A paged run can stop early once it has enough confirmed issues, in which case `page.total` counts those confirmed so far and `page.total_exact` is `false`. `--all` and `--group-by repo` attempt every candidate and also report `page.total_exact: false` for incomplete results. Groups count repositories containing confirmed issues.
- **Discovery with `--new-since-last --github`** checks only the requested page of new matches in verify mode. Confirmed exclusions leave the queue. An issue GitHub could not check stays queued for the next run and makes the result partial (exit `1` when there are no confirmed new issues). Overlapping checks may report the same issue twice. An interrupted check leaves unacknowledged issues pending. `page.pages` and `page.next_page` follow the whole queue even if every issue on this page was removed. `page.total` subtracts only rows filtered out on this page. When other pages exist, their positions still count as candidates and `page.total_exact` is `false`.
- **Missing issues** include deleted issues, numbers that identify pull requests, repositories GitHub cannot find, and Wave rows without a usable GitHub reference. Verify mode counts them in `meta.github_check.missing`, omits them, and removes them from discovery without making the result partial. Rate limits, refusals, server errors, timeouts and spent budgets leave issues unverified. With other filters (including `--state all --no-pr`), `--github` only annotates rows. Missing issues stay listed with `github: null` and `github_missing: true`.
- **Human output**: Issue rows end with a verdict such as `[GitHub: available]`, `[GitHub: taken: open PR #12]`, `[GitHub: taken: assigned to al]`, `[GitHub: taken: closed]`, `[GitHub: unknown: open PR else/where#7 may close this issue]`, `[GitHub: not found]`, or `[GitHub unavailable]` (the check failed), and a footer summarizes the check, for example `GitHub: 39 of 39 matching issue(s) checked · 11 taken and left out (11 open PR)`. The page line names an inexact total for what it is: `4 of 12 issue(s) confirmed so far` (GitHub-confirmed issues or title-search matches), `1 of 3 candidate issue(s) across queue pages` (new issues), or `1 of 100 issue(s) (Wave total, listing incomplete)` (a listing read only in part). `issue show --github` prints `GitHub: <verdict>`, `GitHub state`, `GitHub assignees`, one `GitHub PR:` line per PR (or `GitHub PRs: none`; for a `truncated` status a line says `GitHub PRs: incomplete PR history (up to 100 timeline events and 25 closing PRs)`, or `GitHub PRs: not read`), and `GitHub as of`; `watch check` and `watch log` describe `github_changed` events with a readable summary instead of raw JSON. Drips applicants appear in the row verdict (`[GitHub: available · 2 applicants]`), in `issue show --github` as `GitHub applicants: 2 distinct (alice, bob) · first … · latest …`, and in change summaries (`2 applicants`). Disagreements with Wave appear in `issue show --github` as `GitHub disagrees with Wave: …` and in the footer, such as `· 4 out of date on Wave (1 assigned, 2 open PR, 1 closed)`. `watch check --github` reports a `github_changed` event when a Drips application newer than any seen before appears.
- **Cold reference lookups**: Resolving an uncached `OWNER/REPO#N` or GitHub issue URL may fetch the public GitHub issue title even without `--github` to narrow Wave's search before verifying an exact repo/number match. `--offline` suppresses that lookup.
- **Wave snapshot caveats**: Wave data can change between requests, and a missing Wave `prLink` does not prove no PR exists on GitHub. `dwave repos` availability columns are Wave-based only. Verify candidates with `--github` and confirm availability on Wave before applying.

For a short list of candidates, `issues --preset unassigned --github --limit 1` checks enough issues to fill the page and confirm the next result. A verified prefix in the cache can avoid GitHub requests entirely. The REST fallback stops before making any more requests once it has enough results. A GraphQL request can still verify a whole batch. Use `--all` to check every match. In `issue show`, `--body` adds the description to human output. The JSON record already includes the body when Wave provides one.

## Companion Agent Skill & Rust Library

- **Agent Skill**: [`skills/dwave/SKILL.md`](https://github.com/freesialuo/dwave/blob/main/skills/dwave/SKILL.md) provides concise rules and JSON recipes for AI coding agents driving `dwave`.
- **Rust Library (`wave-core`)**: [`crates/wave-core`](https://github.com/freesialuo/dwave/tree/main/crates/wave-core) exposes the synchronous `Engine`, `HttpWaveSource`, `Gateway` (budget, rate limiting, retries), SQLite `Store`, `Watcher`, `GitHubClient`, and typed `Issue`, `IssueState`, `Program`, `Repo`, `Wave`, and `WaveStatus` projections (`TryFrom<&serde_json::Value>`) that retain unrecognized fields in `extra`.

**Upgrading from 0.3.1**

Run `dwave repos` online once for each query you need offline. The CLI now caches a whole catalogue and cannot reuse individual repository pages from 0.3.1. Rust callers constructing `ListingOptions` can use `..Default::default()` for the new `hold_new` field. When constructing an ordinary `Listing` directly, set `held: None`.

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
