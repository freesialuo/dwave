---
name: dwave
description: Find and inspect Drips Wave issues and track watched issues using the unofficial dwave CLI.
---

# Drips Wave issues

Use this skill when asked to discover or triage Drips Wave issues, or to check a local watchlist. `dwave` is an unofficial, read-only client; it cannot apply or comment for the user.

Check that `dwave` is installed (`dwave --version`). To isolate a run, point `--db` / `DWAVE_DB` and `--config` / `DWAVE_CONFIG` at scratch paths; do not override `HOME`. If missing, install with `npm install -g @freesialuo/dwave` (Node.js 22+) or `cargo install --path crates/dwave` from `https://github.com/freesialuo/dwave`. Consult `dwave --help` or `dwave <command> --help` if needed. Use `--json` for commands whose output you interpret, and report errors or incomplete/stale results rather than treating them as complete.

Prefer cached results where practical. Use `--explain` before expensive queries. It reports `Full sync size` (pages of a complete sync; JSON `estimated_requests`) apart from `Next run` (what the next run spends; JSON `next_run.requests`, with `suggested_max_requests` when the budget is too small). For a scoped sync of unknown size it spends 1 probe request, plus the program record and a single `--repo`'s UUID lookup when not cached (JSON `measured`); these count against `--max-requests` but are stored, so the next run within `listing_ttl` does not repeat them. Page listings and already-sized scopes are never probed, and `--offline --explain` makes no requests (an unmeasured scope then shows `Full sync size: unknown`, and a `--repo` shows as pushed only after `repos` or an earlier query cached its ID). Narrow searches with `--repo` or presets before raising `--max-requests`, and do not loop `--fresh`. Watch checks are on demand, not push notifications.

Cost: `untouched` lists in one page (but syncs its whole scope with `--github`), while presets with local filters (`unassigned`, `high-value`, `open-pending-0`) and `--new-since-last` sync roughly 25–40 pages program-wide on a fresh cache (Stellar). A single `--repo OWNER/REPO` makes any preset about 2–3 requests, so discover repositories with `dwave repos` first (`repos --search NAME` finds a repository's exact name: Wave's search is a loose fuzzy match with no relevance order, so without `--sort` dwave ranks the matches by name closeness: exact `owner/name`, exact bare name, prefix, all words contained, then loose matches; ties by open-issue count, then name). `issues --sort updated|created|points` is descending with ties broken by the other timestamp, then repository, issue number, and Wave ID; issues without points sort last. For issues, `--search` matches a case-insensitive substring of the title. For program-wide paged searches, `page.total_exact: false` means only the confirmed matches have been counted; any listing or `repos` catalogue that read only part of its scope (for example after a budget stop) reports it too, with totals counting only what was read. On a partial response, check the warnings even when `page.next_page` is null. Multiple different `--repo` values fall back to the expensive program-wide scope; query one repo at a time. If a budget error suggests `--max-requests N`, rerun once with it or narrow with `--repo`.

Program-wide questions ("which repositories…", "how many issues per repository…") never need a script or `curl`:
1. **Repositories:** `repos` fetches and caches the whole matching catalogue (1 request per 100 repositories plus the program record: about 11 cold on Stellar's 930), sorts it locally, then pages; changing `--sort`, `--limit` (max 100), or `--page` within `listing_ttl` costs 0 requests. Follow `page.next_page` until it is `null`. `--sort issues|stars|forks|available|weighted`, all descending (default `issues`, or name closeness with `--search`). Columns: `ALL OPEN` = Wave's `issueCount` (includes assigned issues and ones with a PR); `AVAILABLE` = open, no assignee, no Wave PR link; `WEIGHTED PTS` = their points × multiplier; `POINTS LEFT` = the repo's remaining points budget (`pointsRemaining`); `-` = unknown, `0` = known zero. Records keep Wave's fields (`pointsMultiplier`, `pointsRemaining`, `issueCount`, `repo.tags`) plus `dwave_available` (`{issues, points, weighted_points, as_of}`, or `null` until the `unassigned` scope is completely synced). Plain `repos` never requests issues (stale counts come with an "as of" warning); `sync --scope unassigned` (about 26 requests cold) fills them, and `--sort available|weighted` syncs that scope itself (about 37 requests cold in all). `AVAILABLE`/`WEIGHTED PTS` are Wave-based, not GitHub-verified (Wave's PR flag lags GitHub), so they can include taken issues; for verified counts use `issues --preset unassigned --group-by repo --github` (add `--repo` to narrow). A partial result says how many repositories were listed; rerun without `--fresh` to continue. `waves` shows each wave's `budgetUSD`; its table shows START/END in local time with a `WHEN` countdown, while JSON keeps Wave's UTC `startDate`/`endDate`.
2. **Per-repository counts:** `issues --preset unassigned --group-by repo` returns one `{repo, repo_id, issues, points, weighted_points}` row per repository over the whole matching set (weighted = points × multiplier). It shares its cache scope with `sync --scope unassigned` (about 26 requests on a fresh Stellar cache, then 0 while fresh). Check `--explain` first (at most 2 requests cold): it reports the full sync size, whether the cache is fresh, what the next run fetches and costs, and the budget. Groups are ordered by issue count, then weighted points; `--sort points` orders by total points, `--sort updated|created` by each group's newest issue. Add `--github` for GitHub-verified counts (it needs `--no-pr` or `--unassigned`, else exit 2). Use `--all --ndjson` instead of looping `--page` when you need every matching issue.
3. **Drill in:** `issues --preset unassigned --repo OWNER/REPO` reuses the same synced scope at no extra cost.

Wave data is a snapshot. A missing Wave PR link does not establish that no PR exists: in a sample, about 4–6% of Wave "no PR" issues already had an open closing PR on GitHub. Verify with `--github`: with a token (`GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth login`) it costs 1 GitHub request per 100 issues, cached per issue for `github_ttl` (30m); without one, 2 or more requests per issue (warns about 60 requests/hour). GitHub requests count against `--max-requests`; `--offline` never calls GitHub, `--fresh` refetches. With an availability filter (`--no-pr`/`--unassigned` or a preset such as `unassigned`/`untouched`, default open state, no `--has-pr`/`--assigned`), `issues --github` reads the whole matching set and lists only issues GitHub shows open, unassigned, and with no claiming PR (an open PR, draft or not, that closes the issue or is in the same repo and mentions it); issues it could not check are left out and the result is partial; a paged run reports `page.total_exact: false`. Other filters only annotate rows. Read each issue's `github.available` (`null` means unknown, never available) and `github.taken_by`, and `meta.github_check` for counts (`verified`, `taken`, `removed`, `unverified`). `issues --github --explain` states the GitHub cost (`next_run.github`) without calling GitHub. Limits: first 20 assignees, first 25 closing PRs, last 100 link events; the REST fallback cannot tell whether a mention closes (`closes: null`), so a free issue mentioned by an open PR in another repository is unknown without a token, as is a free issue with more than 100 link events (`github.truncated`). A rejected token or an unreachable GitHub stops the check with one warning (no REST fallback). With `--new-since-last --github`, follow `page.next_page`: it covers the whole queue of new issues even when GitHub removed rows from a page. Present results with `meta.as_of`, `meta.partial`, and any warnings. The public API exposes no applications (pending counts are always 0), so `--pending`, `--never-applied`, `untouched`, and `open-pending-0` cannot detect applicants; never claim an issue has no applicants. Verify availability on Wave and GitHub before recommending that someone apply.

## Recipes

```sh
dwave --json waves --current
dwave --json preset list
dwave --json repos --search wallet --language Rust
dwave --json repos --limit 100 --page 2
dwave --json repos --sort available
dwave --json issues --preset unassigned --group-by repo --explain
dwave --json --offline issues --preset unassigned --explain
dwave --json sync --scope unassigned
dwave --json issues --preset unassigned --group-by repo
dwave --json issues --preset unassigned --group-by repo --github
dwave --json issues --preset unassigned --repo owner/repo --github --explain
dwave --ndjson issues --preset unassigned --all
dwave --json issues --repo owner/repo --preset untouched --limit 20
dwave --json issues --repo owner/repo --unassigned --min-points 100 --explain
dwave --json sync --scope untouched --repo owner/repo
dwave --json issue show 'owner/repo#123' --github
dwave --json watch add 'owner/repo#123'
dwave --json watch list
dwave --json watch check --github
dwave --json watch log 'owner/repo#123'
```

Replace example references with actual values. Typical flow: `repos` (paged) or `issues --group-by repo --github` to pick a repository, then `issues --repo ... --preset unassigned --github` (lists only GitHub-verified available issues), and `issue show ... --github` for details on a candidate. Use `--offline` for cached reads and `--fresh` only when a refresh is needed.

For `watch check` and `issues --new-since-last`, exit `10` means confirmed changes (even if `meta.partial` is `true`), `0` means a complete check with no changes, `1` means an error or a partial check without confirmed changes, and `2` means a usage error. Always inspect `meta.partial` and `meta.warnings`. Summarize observed changes without claiming an application or other write was made.

The first successful `watch check` for an issue records its baseline; `issues --new-since-last` seeds its baseline on the first complete run (program-wide this costs about 40 requests / 11 MB, then about 3 per run; seed with `--repo OWNER/REPO` to keep it to a few requests, or pass a larger `--max-requests` once). Use `watch check` without `--github` to check only Wave, and `watch rm REF` when asked to stop tracking an issue.

Resolving an uncached `owner/repo#N` or GitHub issue URL may perform a public GitHub title lookup even without `--github`; matching against Wave still requires an exact repository and issue number match. `--offline` suppresses that lookup. GitHub timeline PR signals may include references that do not close the issue, and visibility depends on token permissions.
