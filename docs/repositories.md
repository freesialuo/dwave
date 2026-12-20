# Repositories

`dwave repos` lists a program's repositories with their issue counts and points, can add GitHub merge health, and can summarize one repository's assignment activity in a wave.

## Listing repositories

`dwave repos` shows one row per repository with these columns (`-` means unknown, `0` a known zero; the `REPO` column widens to the longest name and is never truncated):

| Column | Meaning |
|---|---|
| `ALL OPEN` | Wave's own count of the repository's open issues (`issueCount`), including assigned issues and issues that already have a PR |
| `AVAILABLE` | Open issues with no assignee and no Wave PR link, counted from the cached `unassigned` scope; `-` until that scope is completely synced |
| `WEIGHTED PTS` | Points of those available issues times the repository's multiplier |
| `POINTS LEFT` | The repository's remaining points budget (`pointsRemaining`). It only limits the maintainers adding new issues to the program; issues already listed still pay their full points |
| `MULT` | The repository's points multiplier |

`AVAILABLE` and `WEIGHTED PTS` are Wave-based and not verified against GitHub. They rely on Wave's PR flag, which can lag GitHub (see [Wave PR status lags GitHub](issues.md#built-in-presets)), so they can include issues that already have an open PR or an assignee on GitHub. For GitHub-verified counts per repository, run `dwave issues --preset unassigned --group-by repo --github` (add `--repo OWNER/REPO` to keep it cheap).

### Search, sorting, and paging

`dwave repos` fetches every repository matching the program, `--search`, and `--language` (one request per 100 repositories, plus the program record when it is not cached: about 11 requests for Stellar's ~930 repositories on a cold cache), sorts that whole set locally, and then pages it. `--sort issues|stars|forks|available|weighted` orders by `ALL OPEN`, stars, forks, `AVAILABLE`, or `WEIGHTED PTS`, all descending (ties fall back to the other availability column for `available` and `weighted`, then `ALL OPEN`, then the name).

Without `--sort`, the order is `issues`, except with `--search`: Wave's search is a loose fuzzy match over names and descriptions with no relevance order, so `dwave` ranks every match locally by how closely the repository name matches the text (case-insensitive): the full `owner/name` equal to it, then the bare name equal to it, then either starting with it, then the full name containing every word of it, then everything else Wave matched. Within a tier, `ALL OPEN` then the name decide. Use `dwave repos --search <name>` to find a repository's exact name for `issues --repo`. Because Wave's search misses some repositories, an empty search result is not an exact zero (`page.total_exact: false`) and comes with a warning naming `dwave issues --repo OWNER/REPO`, which resolves such a repository through its issues; `--search` with an explicit `--sort` orders every match by that key instead.

`--limit` sets the page size (1–100) and `--page N` continues exactly where page N-1 stopped; the footer and the JSON `page` object (`total` repositories sorted, `pages`, `next_page`) say which `--page` to request next. The catalogue is cached for `listing_ttl` per program, search, and language set, so changing `--limit` or `--page`, or sorting by `issues`, `stars` or `forks`, afterwards costs 0 requests; `--sort available|weighted` may sync the available issues, and `--sort merge-speed` may read GitHub health.

### Available counts and their cost

`--sort issues`, `stars`, and `forks` never request issues: they read `AVAILABLE` and `WEIGHTED PTS` from the cache, and when those counts are older than `listing_ttl` they still show them with an "as of" warning. Fill or refresh them with `dwave sync --scope unassigned` (the same scope as `dwave sync --unassigned --no-pr`; about 26 requests on a cold Stellar cache, incremental afterwards). `--sort available` and `--sort weighted` sync that scope themselves first (about 37 requests in all on a cold Stellar cache, within the default budget of 50; at most one program request, `--fresh` included); if the default budget cannot cover the first sync, the run raises it as a scoped sync does (an explicit `--max-requests` that is too small fails with a suggestion instead, and the catalogue stays cached).

The size of the complete catalogue determines the issue sync. With zero matches, `repos` skips it. With one identified repository, `repos --sort available` and `repos --sort weighted` reuse a compatible complete cache or sync just that repository. A page size of one still ranks all matching repositories. For multiple matches, plan for the program-wide cost above.

If the budget runs out partway through the catalogue, the result is marked partial with a warning saying how many repositories were listed and sorted; rerun without `--fresh` to continue from the next upstream page. A listing that stays short of Wave's own repository count, or whose pages keep repeating, is never cached as complete: it stays partial with a warning and `page.total_exact: false`. `repos` supports `--json` / `--ndjson`, `--fresh` refetches the catalogue, and `--offline` serves the cached one (an unfinished one as partial). The JSON records are described in [JSON output](json-output.md#repository-records).

## Issue farms

Once the `unassigned` scope is synced, a repository whose available issues look templated gets a `^ FARM` line under its row, for example `^ FARM  90/90 by some-author (100%) · 88/90 similar titles (98%), e.g. "Pin parse_amount boundary behaviour"`. A farm has at least 10 available issues, and one author (`gitHubAuthorLogin`) filed at least 80% of them or at least 50% share one title template. Titles are compared after lowercasing and replacing numbers, code identifiers (`snake_case`, `camelCase`, paths, calls) and backtick- or double-quoted spans with one placeholder; a title joins a cluster when its first 12 tokens have a Jaccard similarity of at least 0.6 with the cluster's first title. It is computed locally from the cached scope and costs no requests. `--hide-farms` leaves farms out before sorting and paging (with a warning, and no effect, while the scope is not synced).

## Merge health

`dwave repos --health` adds GitHub merge health to the repositories on the listed page, never to the whole catalogue. For each repository, one GitHub GraphQL query reads the 60 most recently updated merged pull requests, the 40 most recently updated closed (unmerged) ones, and the open count. Up to 20 repositories share one request, so a page of 100 costs at most 5 requests. Over the 30 days before the health's `as_of` it derives:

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

## Assignment activity

`dwave repos --repo org/project --activity --wave current` accepts a wave number too. It reads the repository's Wave issues across all states and batches up to 100 verified issue numbers per GitHub GraphQL request. Each issue's history is cached for `github_ttl`, but only a read made after the wave started counts, and once the wave is over a read made before its end is fetched again even within `github_ttl`. `--offline` uses only cached data: the Wave program, schedule and issue listing as well as the histories, and a listing older than `listing_ttl` makes the result partial. Uncached histories require a token. Ordinary repository listings skip these reads. The sample covers issues visible to Wave at listing time. An assignment counts when its event falls on or after the wave start and strictly before its end. Between rounds `--wave current` is a usage error (exit 2), and a wave that has not started yet is rejected.

JSON and NDJSON return one object. `assigned_issues` counts distinct issues with assignment events. `last_assignment_at` is the latest such event observed, including reassignments. `carryover_issues` counts issues already assigned at the start. `unassigned_issues` and `reassigned_issues` count issues with a removal and those with a subsequent assignment in the window. Counts can overlap.

`median_seconds` measures time from the first visible in-wave application by anyone to the first assignment in that wave, one sample per issue. It is null without reliable matches. Compare `timing_samples` with `assigned_issues`. Incomplete timelines or comments cannot supply a timing sample. Each query reads up to the latest 100 assignment events and 20 comments per issue. Missing or truncated evidence makes counts provisional.

Check `listed_issues`, `skipped_issues`, `verified_issues`, `observed_issues`, `complete_issues`, `timelines_complete`, `comments_complete`, `cached_issues` and `requests` for coverage and cost. `listing_as_of` dates Wave data, while `oldest_observation_at` and `observed_at` date GitHub observations. Zero observed assignments with incomplete coverage cannot establish inactivity.

Activity is a report, so a partial result can still exit 0. Read `meta.partial` and `meta.warnings` in JSON or NDJSON.
