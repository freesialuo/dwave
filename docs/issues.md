# Finding issues

`dwave issues` queries a program's issues, and `dwave sync` fills the local cache for the same scopes. This page covers filters, presets, how queries are executed and what they cost, per-repository roll-ups, and inspecting a single issue. For GitHub verification (`--github`), see [GitHub cross-checking](github.md).

## Filters and presets

`dwave issues` and `dwave sync` support `--preset <name>` / `--scope <preset>` plus explicit filter flags. Explicit flags override preset fields; repeating `--repo` or `--label` replaces the preset's corresponding list. `issues` also accepts `--sort updated|points|weighted|created` (default `updated`, descending; ties fall back to the other timestamp, then repository name, issue number, and Wave ID, and issues without points sort last under `points`; a passthrough page listing keeps Wave's order), `--limit <n>` (default `20`), `--page <n>` (default `1`), `--group-by repo`, `--all`, `--new-since-last`, `--github`, `--full`, and `--explain`.

### Server-pushed and local filters

- **Server-pushed** (evaluated remotely and re-checked locally): `--state <state|all>` (default `open`), `--never-applied` / `--has-applications`, `--has-pr` / `--no-pr`, and a single `--repo <OWNER/REPO>`. On a cold cache, a single `--repo` usually costs one extra request to resolve its Wave repository UUID (cached afterwards, and skipped if `dwave repos` or a cached Wave issue of the repository already supplied it). Wave's repository search is fuzzy and can miss a repository that is in the program, so a miss proves nothing: `dwave` then looks for one of the repository's Wave issues, which carries its UUID, with a Wave issue search for the repository's name (1–2 requests, matched exactly by repository and program) and then the first page of the program's issues (1 request). A repository is an error that points to `dwave repos --search` only when a complete `dwave repos` catalogue of the program, cached within `listing_ttl` (and not under `--fresh`), lacks it. A repository neither resolved nor proven absent is not listed (scanning the whole program instead would cost hundreds of requests): the result is empty and partial (`meta.partial`, inexact total), with a warning that says why and how to record the UUID (`dwave issue show OWNER/REPO#N`, or `dwave repos`, which reads the whole catalogue). When a repository-scoped listing holds none of the repository's issues and its cached UUID was not confirmed within `listing_ttl`, the UUID is rechecked (the same lookups) at most once per `listing_ttl`: a changed UUID is replaced and the repository listed again, and one that cannot be confirmed makes the empty result partial with a warning that names `dwave issue show OWNER/REPO#N` (a found issue records its repository's current UUID). Later runs within `listing_ttl` do not repeat that recheck: they serve the empty result as the best evidence, not partial, with a warning that says so. `--offline` never resolves remotely. `--explain` resolves the UUID only when it has to measure a scope of unknown size (see [Explaining a query](#explaining-a-query)), and for a repository it can neither resolve nor prove absent it measures nothing and carries the run's warning instead; otherwise, and always with `--offline`, it shows the program-wide plan until the UUID is cached, so run `dwave repos --search` first to see the narrowed plan.
- **Local-only** (require syncing the matching remote scope first): `--pending <N|N..=M|..=M|N..>`, `--assigned` / `--unassigned` (`--unassigned` also narrows the synced scope to issues with no Wave applicant assigned; the local check also counts GitHub assignees), `--min-points <n>`, `--max-points <n>`, repeatable `--label <name>` (AND), multiple different `--repo <OWNER/REPO>` values (OR over the program-wide scope, so expensive; run one `--repo` at a time for cheap queries), `--updated-since <dur>`, and `--sort points|weighted|created`.

For open issues, `--unassigned` or `--no-pr` without `--assigned` or `--has-pr` excludes work with a Wave completion timestamp, a recorded resolution or a numeric award (including zero). GitHub can still show that issue as open. Age and applicant counts alone do not establish completion. Use `--state all` without candidate filters to inspect history.

`--exclude-applied` leaves out issues you already applied to. See [Applications](applications.md#leaving-out-issues-you-applied-to).

### Weighted ranking

`dwave issues --preset unassigned --sort weighted` orders candidates by `points × pointsMultiplier`, rounded once per issue. For example, 150 points at 4× ranks above 200 points at 2×. A missing multiplier defaults to 1. Unknown points sort last. This view adds `WEIGHTED` beside `POINTS` and `dwave_weighted_points` (an integer or `null`) to each issue in JSON and NDJSON. `--min-points` and `--max-points` always compare the original score, including fractional values, against inclusive bounds. Use `--github` to verify availability.

### Title search

`issues --search TEXT` matches a case-insensitive, literal substring of the issue title. For example, `--search Card` matches `ProposalCard`. Use a single `--repo OWNER/REPO` to keep the scan small. Searches share cached listings across keywords. A complete program-wide search with `--all` can exceed the default request budget, so use `--explain` to inspect its cost.

### Task categories

```sh
dwave --program stellar issues --repo OWNER/REPO --preset unassigned --github --classify
dwave --program stellar issue show 'OWNER/REPO#123' --github --classify --body
```

`--classify` can attach several categories to one issue: `contract` for smart contracts, `integration` for SDK or service integrations, `frontend`, `test`, and `docs`. With no matching evidence, it reports `unknown`. Read the reasons to see which labels, title text or available description matched. The result is a starting point for reviewing the issue's actual scope. A repository's stack alone supplies no task category.

Classification uses the issue rows already available to the command. It adds no requests and preserves selection, ordering, and pagination. `--classify` conflicts with `--group-by` and `--explain`. JSON adds a `classification` array of objects with `category` and `reasons` fields. Use `issue show --body` if you need more context for a match or an unknown category.

## Execution modes

Inspect the mode a query uses with `--explain` (see [below](#explaining-a-query)).

- **Passthrough**: When every active filter and sort is server-pushable (and `--full`, `--new-since-last`, `--group-by`, `--all`, and a verifying `--github` are not set), `dwave` fetches only enough pages to satisfy `--limit` and `--page`. A paged program-wide title search scans issues in update order until it confirms a match on the next page, exhausts the scope, or reaches its request budget. After a budget stop, repeat the query to continue from the saved cursor. For a paged program-wide search, `--fresh` restarts at the newest issues.
- **Scoped sync**: For repository title searches, whole-set queries, and filters or sorts that require a synced listing, `dwave` syncs the narrowest remote scope into SQLite. Subsequent runs within `listing_ttl` make zero requests; afterwards they run incremental `updatedAt` syncs with an overlap window (`overlap`) and an automatic full resync every `full_interval` (24h) when the estimated page count fits the remaining budget.

`--has-pr` and `--no-pr` follow Wave's own classification, which can count an issue as having a PR even when its `prLink` is null. `--has-pr` lists such an issue with `prLink` still null, adds `"dwave_has_pr": true` to its record and says how many there are in a warning; `--no-pr` leaves it out. The classification does not say that a PR is open, or which one it is: check with `--github`. An incremental `--has-pr` or `--no-pr` sync checks both sides of Wave's PR filter in the same update window (at least two page requests). Offline, a broader cached listing without the filter cannot supply the classification, so the result is partial. A paged open `--no-pr` query checks for a further match before advertising another page. See [upgrading an older cache](cache.md#refreshing-older-candidate-listings).

Incremental listings with `--never-applied` or `--has-applications` also check recent issues on the opposite side of Wave’s application filter. An issue leaves the cached listing when Wave moves it to that side, even when its pending count is zero.

**Request budget.** If the budget runs out mid-sync, `dwave` saves the cursor, marks `meta.partial = true`, and warns `request budget reached; rerun to continue from the cached cursor`: rerunning the same command (without `--fresh`) continues where it stopped. When a scope's first full sync does not fit the remaining budget and you did not pass `--max-requests`, the run raises its own budget to the measured size plus 5% for retries (rounded up to a multiple of ten, at most 400 requests) and says so in a warning, such as `raised it to 170 for this run (pass --max-requests to cap it)`; resuming an interrupted full sync raises it the same way for the pages left, and 400 bounds the whole invocation however many syncs it runs; a full `dwave sync --scope unassigned` of the whole program then needs no flag. An explicit `--max-requests` stays a strict cap: if the sync does not fit it (or needs more than 400 requests), the error suggests a concrete value: rerun once with `--max-requests N` (later runs sync incrementally), or narrow with `--repo OWNER/REPO`. When the cap ends a single `--repo` run before the repository's Wave UUID is found, the error names that step instead of the program's size and suggests a slightly larger `--max-requests`, or rerunning the same command when what the first run cached leaves the same cap enough.

**Short listings.** A full sync (or page listing) that reaches Wave's last page with fewer distinct issues than Wave counts, for example because issues moved between pages during the sync, is never reported as complete: the listing stays `meta.partial = true` with `page.total_exact: false` and the warning `Wave counts N issues in this scope but its last full sync listed M …`, `--new-since-last` defers discovery, the issues the earlier sync held are not marked gone, and a full sync after `listing_ttl` retries it when it fits the budget (or pass `--full`). Rows of other programs that Wave serves in the scope count toward its total. When two full syncs in a row end short by the same number of issues, Wave's count evidently exceeds what it serves: the second is taken as complete (not partial, discovery resumes) with the warning `Wave counts N issues in this scope but its last two full syncs both listed only M …`.

Overlapping runs in separate processes take an advisory scope lock and fall back to cached results with a warning rather than fetching twice.

When you drill into one repository, a compatible full program scan that started after the repository's last observation can supply newer results. An unfinished scan cannot replace a complete repository snapshot. Use `issues --repo OWNER/REPO --full` to request a full sync of that repository.

## Explaining a query

`--explain` works on `issues` and `sync`. The plan lists the mode, the `remote` query, the `local` filters applied to cached rows, the scope's size, whether the cache is fresh, what the next run would fetch and what that costs, and the request budget. Size and cost are reported separately:

- `Full sync size: N pages (M issues in scope)` is what a complete sync of the scope takes (`Uncached fetch size: N pages` for a passthrough listing), whatever the cache holds.
- `Next run:` is what the next run would actually spend: `0 requests (cache is fresh)`, a page or two for an incremental sync, or a full sync plus any program record, `--repo` lookup, and size probe it still needs. When a first full sync will not fit the budget, it adds `more than the request budget, so the run raises it to S (--max-requests caps it)`, or with an explicit `--max-requests` (or above the 400-request ceiling) `exceeds the request budget, rerun with --max-requests S`.
- `Measured with: N requests (stored for the next run: …)` appears only when the explain itself made requests.

Before spending a request, `--explain` uses what the cache already knows: the scope's own stored probe, the exact total of a cached page listing with the same filters, or an upper bound (`at most`) from a broader cached scope. A scoped sync whose next run is a full sync of unknown (or only bounded) size is then measured with one `limit=1` probe request, plus the program record if it was never cached and usually one repository lookup for a single `--repo` whose UUID is unknown. These requests count against `--max-requests` and are stored, so a run within `listing_ttl` does not repeat them and the measurement costs nothing extra overall; a probe that finds a never-synced scope empty has already synced it. Passthrough listings and scopes of known size are never probed, and `--offline --explain` never makes a request (an unmeasured scope then shows `Full sync size: unknown`). For example, all open Stellar issues take about 81 pages: a cold `dwave issues --state open --sort points --explain` spends 2 requests (program record and probe) and says the run raises its budget to 90 (with an explicit `--max-requests 50` it suggests `--max-requests 90` instead), after which the run spends 81 requests. If a real run hits the same limit, its error reads `scope needs about N page requests …; rerun once with --max-requests S`, and the rerun does not probe again within `listing_ttl`.

With `issues --github --explain`, the plan adds a `GitHub check:` line computed from the cache, such as `at most 1 request (39 issues to check, 0 of them cached; 100 issues per request)`. Without a token, positive request counts are estimates (`bound: "about"`). A missing issue or a resumed check can take just one request, while a long timeline can take several. It never calls GitHub, and when the matching issues are not cached yet it says so instead of counting them. If the Wave and GitHub requests together exceed the budget, the line suggests a `--max-requests` value.

The JSON form of the plan is described in [JSON output](json-output.md#explain-plans).

## Built-in presets

`dwave preset list` shows these with estimated costs:

| Preset | Filter | Cost on a fresh cache (program-wide) | Notes |
|---|---|---|---|
| `untouched` | `state=open`, `--never-applied`, `--no-pr` | 1 page (passthrough); ~38 pages when synced (`--new-since-last`, `--full`, `--sort points\|weighted\|created`, `--github`) | Open issues with no Wave PR link |
| `open-pending-0` | `state=open`, `--pending 0`, `--unassigned`, `--no-pr` | ~25 pages | Same results as `unassigned` in practice (see below) |
| `unassigned` | `state=open`, `--unassigned`, `--no-pr` | ~25 pages | Open unassigned issues with no Wave PR link |
| `high-value` | `state=open`, `--unassigned`, `--min-points <high_value_min_points>` | ~32 pages | Fits the default budget of 50 requests. Default threshold is `200`, the official High tier (configurable via `dwave config set high_value_min_points <n>`) |
| `repo` | `state=open` | repository-dependent | Requires at least one `--repo OWNER/REPO` |

Page counts are rough figures for the Stellar program (about 930 repositories and 8,000 open issues, 100 issues per page) and grow with the program. Adding a single `--repo OWNER/REPO` makes any preset cheap (about 2–3 requests on a fresh cache). Later runs within `listing_ttl` are free, and incremental syncs usually take a few requests.

- **Wave application counts can be incomplete.** Pending counts can stay at zero, so `--pending`, `--never-applied` / `--has-applications`, and `open-pending-0` cannot tell whether anyone has applied. Add `--github` to see who applied through Drips: Drips posts an application comment on the GitHub issue from the applicant's account, and dwave reads those comments (see [GitHub cross-checking](github.md)). Check the issue on Wave before applying.
- **Wave PR status lags GitHub.** In a sample of 238 untouched issues, about 4–6% already had an open GitHub PR that closes them (mostly days to two weeks old), because a new PR does not refresh the Wave issue. `issues` queries that filter on no PR (`--no-pr`, `untouched`, `unassigned`, `open-pending-0`) without `--github` add a warning when they list results (on `stderr`, or in `meta.warnings` with `--json`). Add `--github` to these queries to list only the issues GitHub confirms are still available (see [GitHub cross-checking](github.md)).

When saving a preset with `dwave preset save`, omitted `--state` defaults to `open`; pass `--state all` to match any state.

## Discover a repository, then narrow

```sh
dwave repos --search wallet --language Rust        # fuzzy over repo names; caches repo UUIDs
dwave issues --repo owner/name --preset high-value  # ~2-3 requests instead of ~34
dwave issue show 'owner/name#123' --github         # confirm it is still available on GitHub
dwave watch add 'owner/name#123'                   # track one issue, or poll the repo:
dwave issues --repo owner/name --preset untouched --new-since-last
```

See [Repositories](repositories.md) for the `repos` listing.

## Roll up issues per repository

`--group-by repo` counts the whole matching set rather than one page, so it always runs as a scoped sync on the same cache scope as `dwave sync --scope <preset>`. Sync once (the `unassigned` scope takes about 26 requests for Stellar, within the default budget of 50), then roll up and drill in for free while the cache is fresh:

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

## Visible applicant history

```sh
dwave issues --github --max-applicants 0 --unassigned
dwave issues --github --max-applicants 2 --group-by repo --json
dwave issues --github --applicants-wave current --max-applicants 0 --unassigned
dwave issues --github --applicants-wave 3 --json
```

The inclusive limit counts distinct logins in visible Drips application comments. It works alongside the Wave filters. It says nothing about who is still pending. Add `--unassigned` or `--no-pr` to require availability too. The limit is applied before paging and grouping, except with `--new-since-last`, where GitHub filters a page already taken from the queue: a page can come back empty while later pages still match, so follow `page.next_page` even when `data` is empty. Each limit has its own `--new-since-last` queue.

JSON and NDJSON include `github.applications` on checked issues, with `count`, `applicants`, `first_at` when known, `latest_at` and an optional `truncated` flag. Missing, legacy or incomplete history cannot prove a match, even for zero. Online checks refresh legacy projections. Unless already ruled out, these issues are left out, mark the result partial and stay queued for discovery retry. A visible count above the limit already rules out a match. See `meta.github_check.applicants` for `max`, `requires_available`, `over_limit` and `unknown`. A busy thread may remain incomplete after refresh.

By default every visible application counts. With `--applicants-wave current` or a positive wave number, dwave selects comments from the scheduled start (inclusive) to the end (exclusive), then counts each login once. Someone who applies again in a later wave counts in both. An older issue with one application in wave 2 and none in wave 3 passes `--applicants-wave 3 --max-applicants 0`. This leaves issue dates, availability, and `--exclude-applied` unchanged. Omit the limit to see counts without filtering on them.

The selector requires `--github`. Passing `current` when no wave is active, a number that is not in the schedule, or a wave that has not started is a usage error (exit `2`), so pass a number between rounds. A wave without valid start and end dates, or a schedule that cannot be read (budget spent, or `--offline` with none cached), fails with exit `1`. Each resolved window gets its own discovery queue, shared by `current` and its number. The schedule lookup uses the same request budget, including for `--explain`, which still makes no GitHub requests. Offline runs need a cached schedule. A cached summary without individual application times, or a GitHub status read before the window began (or, for a finished wave, before it ended), cannot answer a windowed query. Online checks refresh affected issues, and offline checks report unknown coverage. Without `--max-applicants`, an issue whose window history stays missing or truncated marks the result partial and adds a warning.

## Inspecting one issue

`dwave issue show <ref>` shows one issue with its points, labels and, when verified, a link to its Drips page. It adds the application form for open work, or says why the application is unavailable. `--body` adds the description to human output. The JSON record already includes the body when Wave provides one. `--github` verifies availability (see [GitHub cross-checking](github.md)).

`<ref>` is a Wave UUID, `OWNER/REPO#N` or a GitHub issue URL. Human output shows the verified Wave page. If Wave or a requested GitHub check reports closure, or Wave records completion or settlement, the detail view explains why the application is unavailable. Otherwise it labels the link `Application form`. Check eligibility on Drips, including any assignment restrictions.

JSON and NDJSON keep `wave_url` and `apply_url` even for closed or completed issues. Links require a valid Wave UUID and a matching cached program. A UUID lookup can succeed before the program is cached. Missing links mean verification was unavailable. Formatting never makes a request.

An `OWNER/REPO#N` whose cached Wave UUID Wave no longer has, or whose repository listing under a cached repository UUID holds none of its issues, is looked up again (rechecking the repository UUID, then program-wide); a complete listing under a UUID that the recheck confirms (or that was learned or confirmed within `listing_ttl`) settles that the issue is not in Wave. Either way the command fails with exit `1` and no JSON envelope: definite absence reads `issue "OWNER/REPO#N" not found`, while a lookup that could not settle it adds `(could not complete lookup …)`, which does not prove the issue is absent. A found issue records its repository's current UUID.
