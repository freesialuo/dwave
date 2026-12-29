# Applications and awards

`dwave applied` lists the issues you applied to through Drips, estimates slot usage and points, compares them between runs, and checks a wave's awards. All of it is read-only: `dwave` never applies to issues or posts comments.

## A read-only check-in

Run these on demand. Replace the example repository, issue and wave number. Checks write only to the local cache.

```sh
dwave applied --wave current --changes --github --json
dwave issues --repo org/project --unassigned --github --max-applicants 1
dwave issue show 'org/project#42' --github
dwave repos --repo org/project --activity --wave current
dwave applied --wave 3 --reconcile --json
```

For automation, handle exit 10 before treating a nonzero exit as an error (see [Exit codes](json-output.md#exit-codes)). Inspect `meta.partial` on every run. Ordinary `applied` listings and reconciliation leave the changes baseline alone. Between rounds `--wave current` is a usage error (exit 2) because no wave is active, so pass a wave number instead; `--activity` also rejects a wave that has not started yet.

## Save an issue snapshot

Save one observation before you apply and another afterwards. Use the same wave number in both captures and give each export its own filename. `dwave waves --current` shows the active number. Replace the example issue, wave, login and date.

```sh
dwave issue snapshot 'org/project#42' --wave 7 --user example-user --fresh --json > issue-42-2026-12-26-before.json
# Apply through Drips Wave.
dwave issue snapshot 'org/project#42' --wave 7 --user example-user --fresh --json > issue-42-2026-12-26-after.json
```

Each `dwave/v1` export records the program, wave window, issue IDs and links, weighted points, and selected login. `observed_at` dates the export. `wave_as_of` dates the Wave issue, `wave_program_as_of` and `wave_schedule_as_of` date the window sources, and `github_as_of` dates the GitHub evidence. `applied_at` comes from the earliest visible in-wave application comment for that login. The wave starts at `since` and ends just before `until`. You can also use `--wave current` for a single capture and omit `--user` to select the GitHub token's login or the last cached login.

`applicants.visible_count` counts distinct visible applicants in the selected wave. `application.visible_position` is one-based among those applicants as ordered by their first visible in-wave application. Equal comment timestamps use the existing applicant list's login sort order. That order cannot establish which tied applicant came first. `application.status` is `visible`, `absent` when the complete read has no in-wave comment from that account, or `unknown` when the evidence cannot establish absence. A truncated history yields a lower-bound count and may omit earlier applicants. A later missing comment only describes visibility at the later read. It cannot establish that anyone withdrew.

`pull_requests.links` records GitHub PR URLs with `state` and `closes` (whether the PR closes the issue, or `null` when unknown). `issue.wave_pr_url` records a PR URL supplied by Wave when available. Check `meta.partial`, `meta.warnings` and the evidence times before interpreting either capture. `--offline` makes zero requests and can produce a partial export from the available cache. An unresolved program, wave, or Wave issue stops the capture with an error. `--max-requests` applies to the Wave and GitHub reads. The export omits comment text, credentials and local paths.

## Your applications

The Wave API exposes no applications, but Drips posts a comment from your GitHub account (`@you has applied to work on this issue …`) on every issue you apply to. `dwave applied` finds them with a GitHub search (`commenter:LOGIN "has applied to work on this issue" in:comments is:issue`, 1 request per 100 issues, at most 1,000 results), then reads each issue's comments to date the application and to drop issues you only commented on (with a token, 1 GraphQL request per 100 issues, reading each issue's first 100 comments; without one, up to 3 REST requests per issue, reading up to 300 comments). The login is the GitHub token's (`GET /user`, 1 request, cached); without a token, the last login cached is used even online, so check `meta.applications.login`. Pass `--user LOGIN` to look up someone without a token (unauthenticated search allows 10 searches a minute). Every request counts against `--max-requests`.

- **Columns** include `STATUS`, `REPO#ISSUE`, GitHub `STATE`, `APPLIED (UTC)`, `WAVE ID`, `POINTS`, `MULT`, `WEIGHTED`, `EARNED` and `TITLE`. A dash means unknown or inapplicable. `not in Wave` means Wave has no such issue in the program.
- **Points** come from the existing Wave lookup. For example, 100 base points at 4x show as `100  4x  400`. The weighted estimate uses the same rounding and default multiplier of 1 as `issues --sort weighted`. `EARNED` uses Wave's numeric `pointsEarned` directly, including zero. The Wave applicant must match the requested login. When Wave has no applicant, the login must be the sole GitHub assignee with no conflicting assignee in the Wave record. With `--wave N` or `--wave current`, a conflicting `resolvedInWave` number or ID excludes the award while keeping the application and its status. Without `--wave`, awards from any wave qualify.
- **Totals** show known awards separately from base/weighted estimates for open assigned work and pending applications on unassigned issues, overall and per organization. Closed or completed issues without a known award contribute to neither estimate. Issues assigned to someone else or with ambiguous ownership still count toward the usual application limits where applicable. They contribute no points.
- When you apply to an issue more than once, a wave or `--since` report uses your first visible application in the selected window. A cached first application from before the window cannot rule out a repeat. The command uses dated comments already read by the direct check or repository activity and rechecks unresolved cases within the request budget.
- **Wave details**: an issue whose Wave record is cached costs nothing (whatever its age; `--fresh` refetches it, and `--changes` or `--reconcile` refetch records older than `issue_ttl` in the same repository batches). The rest are looked up by repository: the repository's Wave UUID (cached, or 1 repository search, which also caches the UUIDs of the other repositories it lists), then pages of that repository's Wave issues in every state (100 per request) until each wanted issue is found, so several applications in one repository share requests (typically 1–2 Wave requests per repository on a cold cache, none afterwards). Found issues are cached. Wave's repository search is fuzzy and can miss a repository that is in the program, so a miss proves nothing: the issues of such a repository, and any its listing cannot settle, are looked up one at a time as `dwave issue show OWNER/REPO#N` does (the GitHub title, 1 request; a Wave search by that title, 1–3 requests, matched by repository and number; then the first page of the program's issues, read at most once per run, followed if still unresolved by at most one page for a shorter title fragment verified against the program, full repository name and issue number), and the first one found supplies the repository's UUID, so the rest come from its listing. An issue is `not in Wave` only on definite evidence: a complete listing of its repository's Wave issues lacks it, and that listing showed issues of the repository (so a cached UUID still selects it) and as many issues as Wave counted (for example an issue removed from Wave), or the program's issues all fit on one page that lacks it; a listing without Wave's count proves nothing. That evidence is cached for `listing_ttl` (offline, at any age, except that `--changes` and `--reconcile` accept it only within `listing_ttl` and otherwise report `skipped_offline`) and takes precedence over an older cached record of the issue, which stays cached for `issue show` and `watch check` (Wave was not asked about its UUID); such evidence cached by earlier builds, which also trusted a repository search miss, is ignored. An issue neither way settles is `error`, with a warning naming `dwave issue show OWNER/REPO#N`. A repository renamed on GitHub since Wave listed it can show as `error`, or as `not in Wave` in a program whose issues fit on one page. The lookup counts against `--max-requests` and stops when it runs out; `--offline` makes none. Rows that could not be filled get a warning with the count, the reason, and the fix (rerun without `--offline`, raise `--max-requests`, or `dwave issue show OWNER/REPO#N`); a spent budget or a failed lookup also makes the result partial.
- **Record age** appears in `WAVE READ (UTC)` and `wave_fetched_at` (UTC timestamp, null without a Wave record). It dates the Wave issue read independently of the GitHub search in `meta.as_of`. `SOURCE` shows the lookup result. These fields belong to the records of ordinary and `--reconcile` output; `--changes` lists events instead, so read its `meta.partial`, `meta.warnings` and `meta.applications.changes.complete`. When a refresh fails and a previous record is kept (under `--fresh`, or when `--changes` or `--reconcile` refetch a record older than `issue_ttl`), `wave_lookup` remains `cached` and `wave_refresh_fallback` names the cause: `skipped_budget` or `error` (`SOURCE` shows `cached/budget` or `cached/error`), or `skipped_offline` when `--offline` keeps such a record for `--changes` or `--reconcile`. It is null otherwise. The result is partial. The lookup reuses the program ID already read for `--wave`, even under `--fresh`. No extra requests are needed for timestamps, points or slot estimates.
- **Status** keeps the original counts for scripts. `assigned` includes closed issues assigned to you on GitHub or Wave. `pending` includes all other open issues, even those assigned to other people. The remaining issues are `closed`.
- **Slot usage** comes from `SLOT` and `REASON` (`counts_toward_limit` and `slot_reason` in JSON and NDJSON). `waiting` indicates an application still awaiting assignment. The two flags are true, false or null (`?` in the slot column). Waiting applications and your unfinished assignments use slots unless released. [Assignment to another contributor](https://docs.drips.network/wave/maintainers/participating-in-a-wave/) makes your application inactive even if `excludedFromPendingApplicationLimit` is false. Closed, completed, settled, cancelled or explicitly excluded issues use no slots. Conflicting assignments, missing release data and unconfirmed applications can leave occupancy unknown. Public records may miss withdrawals and rejections. Check the [Drips application limits dashboard](https://docs.drips.network/wave/contributors/solving-issues-and-earning-rewards/#application-limits) for authoritative usage.
- **Estimates** in `meta.applications.slots` include `limit` (15), `occupied`, its `waiting` and `assigned` components, `unknown`, `remaining` and `scope` (`active_wave`, `other_wave`, `since` or `all`). For example, five waiting plus six unreleased assignments use 11 slots, leaving about four. Only a complete active `--wave current` or `--wave N` with no unknown occupancy yields a remaining estimate. Other selections report visible rows and null remaining capacity. A missing comment date keeps a possible match in the window with a warning unless the issue was last updated before the window.
- **Coverage** depends on the selected program and cached search. A definite `not_in_wave` row stays in the application list without using a slot or counting toward the organization cap. A cache miss leaves program membership uncertain. An offline search from before the selected wave began yields a partial result with unknown remaining capacity, even when the cached search contains no applications.
- **Incomplete reads** preserve usable records. If `--fresh` fails while loading the program or schedule, a cached schedule can still select the wave. The rest of that run uses only cached data and reports the failure. An unconfirmed search hit stays visible but contributes no pending point estimate.
- **Organization limits** apply to a single wave. Only `--wave` checks the 15-slot estimate and the cumulative four assignments per organization, warning at or above either limit. `WAVE CAP` uses `orgs[].wave_assigned`, which includes finished and released assignments supported by the selected applications. The program schedule defines the application date window. `--since` can span waves and never applies the organization cap.
- **Caching**: the search, the token's login, and comment reads that found no application are cached for `github_ttl` (offline, an older read that found no application is treated as unknown, so the search hit stays listed as an application without a date); a found application is kept until `--fresh` or `cache prune`. The login is cached per token, under a fingerprint (the first 16 hex digits of the token's SHA-256; the token itself is never stored), so switching `GITHUB_TOKEN`, `GH_TOKEN`, or the `gh auth` account takes effect on the next run (1 request to learn the new login, none when switching back). Offline, a token whose login was never learned is an error naming the fix (run once online, or pass `--user LOGIN`), rather than using another account's login; with no token at all, the last login learned serves, as before. A login cached by an older version, without a fingerprint, is used offline and checked again on the next online run. `--offline` reads the cache only (stale searches add a warning), and `--fresh` searches again. GitHub search lags new comments by a few minutes.
- **JSON and NDJSON** records contain `repo`, `number`, `org`, `title`, `state`, `assignees`, `url`, `updated_at`, `applied_at`, `status`, `wave_id`, `points` (base), `points_multiplier`, `weighted_points`, `points_earned`, `points_bucket` and `wave_lookup`. The bucket identifies which total includes the row (`earned`, `assigned`, `pending` or `null`). `wave_lookup` reports `cached`, `fetched`, `not_in_wave` (definite absence), `skipped_offline`, `skipped_budget` or `error`. Missing Wave details yield null fields. A warning explains skipped or failed lookups.
- **Metadata** under `meta.applications` includes `login`, `applications`, `pending`, `assigned`, `closed`, `pending_limit`, `org_assigned_limit`, `orgs` (counts by `org`), `window` (`since` and `until`, or `null`) and counts by `wave_lookup` outcome. Both `meta.applications.points` and each `orgs[].points` contain `earned` and two estimates, `assigned` and `pending`, each with `points` and `weighted_points`. A total with no known values is `null`. NDJSON repeats this summary on each line.

## Leaving out issues you applied to

`issues --exclude-applied` leaves out the issues you applied to. It needs your login: the GitHub token's, or without a token the last login cached, which may be another account's, so check `meta.applied_check.login`. It is a local filter applied after the listing, so it never changes the Wave query or its cache scope, and `preset save NAME --exclude-applied` stores it in a preset (`sync` ignores it). The known applications come from the cached search (refreshed after `github_ttl`). A page reads past its end by the number of known applications, so it still fills. Because search lags, the listed issues' own comments are then read (1 GraphQL request per 100 listed issues with a token; with `--github`, the applicants that check already read settle an issue without a request), and an issue that shows your application is left out too, with a warning that the page holds fewer rows; `--group-by` reads no comments.

A search hit whose comments were read and showed no application of yours (you only commented, while someone else applied) stays listed only while that read is younger than `github_ttl` and `--fresh` is not given; an older read is repeated before the listing (1 GraphQL request per 100 such issues with a token, within `--max-requests`), and where it is not repeated (`--offline`, `--group-by`, or the budget ran out) the search hit counts as an application and is left out, with a warning, so an issue you applied to after commenting is never listed as a candidate.

`meta.applied_check` reports `{"login", "applications", "excluded", "confirmed", "unconfirmed", "rechecked", "assumed_applied", "as_of", "complete"}`: rows left out by the search, rows left out after reading comments, listed rows whose comments could not be read, search hits whose old read was repeated this run, and search hits counted as applications because their old read was not repeated (an `unconfirmed` row makes the result partial; `assumed_applied` alone does not, since the search already lists the issue as applied; with `--new-since-last` those rows are still delivered, so the exit code stays `10`). Human output ends with `Applied: N issue(s) you applied to left out …`. With `--explain`, `next_run.applied` (`{"requests", "bound", "identity", "search", "comments", "cached", "authenticated", "login_known"}`; `login_known` is whether the login is cached, so no token is needed to find it) and an `Applied check:` line state these GitHub requests without making any. `--offline` uses the cached applications and comment reads.

## Marking watched issues

`watch list --applied` adds `applied` (`true`, `false`, or `null` when unknown), `applied_at`, and `applied_basis` to each watched issue, from the search and the issue's comments, and marks human rows `[applied YYYY-MM-DD]`, `[not applied]`, or `[applied: unknown]`. `applied_basis` says what settled the mark: `comments` (the issue's comments were read), `search` (the search lists it but its comments were not read), `unknown`, or `no_github_reference` (the watched issue's Wave record, and so its GitHub reference, is not cached; a warning names `dwave issue show ID` to fill it in, and the result is partial).

## Application changes

```sh
dwave applied --wave current --changes
dwave applied --wave 3 --changes --user example-user --ndjson
```

The first check saves a local baseline per program, resolved wave number and case-insensitive GitHub login, independently of the watchlist. It needs a complete search, dated applications and current evidence of Wave membership. If one issue has conflicting assignees or an uncertain slot, the other confirmed applications can still start tracking. A check with only unresolved issues cannot start a baseline. If the first check is incomplete, it confirms nothing but remembers the unresolved issues it found, so a later check cannot mistake them for new changes. Repeat to compare.

For example, if GitHub issue status disagrees with GitHub search on one of three applications, the first check saves the two confirmed ones. It exits with code `1`, `meta.partial=true`, `meta.applications.changes.seeded=true` and `complete=false`. When present, `meta.applications.changes.pending` lists each unresolved issue by `repo`, `number` and `reason` (for example, `github_assignees_conflict`). Read `meta.warnings` for the sources. Remaining capacity stays unknown until the application check is complete.

Run `dwave applied --wave current --changes --github --fresh` to recheck. An initial conflict fills in silently once the sources agree. New applications can still trigger events, and later conflicts preserve the last reliable observation for comparison. Confirmed changes can produce exit `10` even during a partial check. A missing issue, stale fallback or unknown owner cannot establish a withdrawal, rejection or freed slot.

The check respects `github_ttl` for search and `issue_ttl` for Wave evidence. A newer cached GitHub issue status can flag a conflict even without opting into PR requests. A prior disagreement between GitHub status and search requires a matching status at least as recent as the search. Cache expiry alone cannot clear it.

`data` contains events instead of the full list. `assigned_to_you`, `assigned_elsewhere` and `unassigned` can occur even if slot usage stays the same. `first_observed_occupied` identifies a newly observed waiting application using a slot. Search may lag, so this event cannot date the application. `slot_occupied` and `slot_released` compare known slot estimates. Every event names its kind in `type` and carries `from` and `to`; these application events also include `repo`, `number`, `url` and `slot_reason`. `remaining_changed` compares known active-wave totals and has only `type`, `from` and `to`. Check `meta.applications.changes` for `wave_number`, `seeded` and `complete`. NDJSON emits one envelope per event or one empty array envelope when there are none.

### Applications a check could not cover

When a run lacks evidence for particular applications, `meta.applications.changes.gaps` lists them by `repo`, `number` and `reason`, and human output prints the same list after any events. It describes this run only: it is never saved, and it is separate from `pending`, which tracks conflicting evidence between runs. The field is absent when there is nothing to list.

| `reason` | Meaning |
|---|---|
| `missing_from_scan` | An earlier check observed the application, but this scan did not include it |
| `not_in_wave` | An earlier check observed it, and Wave no longer lists the issue in the program |
| `wave_details_unavailable` | No Wave record could be read. `cause` is `skipped_offline`, `skipped_budget` or `error` |
| `cached_fallback` | A refresh did not happen, so only an older Wave record is available. `cause` is as above |
| `undated_application` | The application comment could not be read, so its date is unknown |
| `older_wave_record` | The Wave record is older than the one already compared |

An issue appears once per reason, ordered by repository, issue number and reason. A repository known only from an earlier check is in lower case, so compare names case-insensitively. A gap means missing evidence. It never shows a withdrawal, a rejection or a released slot, and the last reliable observation is kept.

For example, a check with a small request budget confirms one assignment and leaves two applications unchecked. It exits `10` for the event with `meta.partial=true` and unknown remaining capacity:

```console
$ dwave applied --wave 3 --changes --max-requests 1
Wave 3 · application changes
org/c#3  assigned to you  unassigned → mine  (assigned)  https://github.com/org/c/issues/3
Not checked in this run. Missing evidence says nothing about a withdrawal, rejection or free slot:
  org/a#1  missing from scan
  org/b#2  cached fallback (skipped budget)
```

```json
"gaps": [
  {"repo": "org/a", "number": 1, "reason": "missing_from_scan"},
  {"repo": "org/b", "number": 2, "reason": "cached_fallback", "cause": "skipped_budget"}
]
```

To recheck, run `dwave applied --wave 3 --changes --fresh` with enough requests (raise `--max-requests` after `skipped_budget`, drop `--offline` after `skipped_offline`), or look at one issue with `dwave issue show org/b#2 --fresh`. Once the evidence is back, its gap disappears and events already reported are not repeated.

If a previous application disappears, remaining capacity becomes unknown. Retry with `--fresh` to refresh search and Wave evidence. If a gap persists, keep the old file and use a new `--db` path for an independent baseline. An older cache can lack explicit assignee evidence. Refresh it online before relying on changes.

### Linked pull requests

`dwave applied --wave current --changes --github` also checks PRs using the issue status cache, shared request budget and GitHub batching. The first usable read for each issue records its existing links. A truncated issue does not block comparison on other issues. Later events include `pr_linked`, `pr_relation_changed` and `pr_state_changed`, with the issue's `repo` and `number`, PR `url`, `relation` (closing, mention or unknown), `state`, `from` and `to`. A mention or merge alone cannot confirm resolution or an award. Missing links do not establish removal. See `meta.applications.changes.github` for `checked`, `unknown`, `truncated`, `seeded` and `complete`. Incomplete PR coverage can make the run partial even when slot estimates are known.

## Assignment history

```sh
dwave applied --program stellar --wave 7 --timeline --user example-user --json
```

This report reads the selected account's GitHub search and the same batched histories as repository activity. It needs a token for uncached histories (up to 100 issues per repository request). Each row covers one issue with a dated application by the selected login during the wave. A repeat application in the wave counts even if an earlier comment predates it. The window includes the start and excludes the end.

- `repo`, `number`, `issue_url` and `applied_at` identify the issue and the selected account's first visible application in the window. `applications` lists visible application comments by `login`, GitHub time `at` and evidence `url` without comment text.
- `events` records each assignment and removal with `kind`, `at`, `actor` and `assignee` when known. For assignments, `visible_applicant_count` counts distinct logins, ignoring case, whose first visible in-wave comment strictly precedes the event. `selected_user_position` and `assignee_position` start at 1. A later comment cannot change an earlier pool. Tied first comments, missing evidence and truncated comment histories can leave a position null.
- `wave_end_assignees` replays the assignment history, including carryovers, up to the end boundary. It is null until a complete history covers that boundary. `current_assignees` comes from the issue observation or, when unavailable, a verified search result. `current_assignees_at` dates that read. An empty list means no supported assignees. Null means unknown.
- `observed_at` dates the history read. GitHub supplies at most the last 100 assignment events and 20 comments. Inspect `timeline_complete`, `applications_complete` and `partial` on each issue. Counts can be lower bounds. A direct comment check can supply an earlier application date when history is truncated, inaccessible or older than the application. A search cached before a completed wave ended also makes the report partial. Search hits without enough evidence to date an application are omitted with a warning when coverage is incomplete. Refresh older activity caches with `--fresh`. Deleted comments and search lag can hide applications.

## Repository and organization totals

```sh
dwave applied --program stellar --wave 7 --summary
```

This report uses the same reads and award checks as `--reconcile`. Rows are ordered by lower-case owner and repository, followed by each owner's subtotal and a final wave total even for an empty wave. In JSON and NDJSON, choose one `level` (`repository`, `organization` or `wave`) before adding rows. `repo` and `org` are null where inapplicable.

| Field | Meaning |
|---|---|
| `applications` | Distinct repository and issue number pairs in the application list, including uncertain hits |
| `waiting` | Waiting for a decision under the slot rules. Open issues assigned elsewhere are excluded |
| `assigned` | Assignments to the selected account including completed work |
| `assigned_elsewhere` | Assignment evidence identifies another account |
| `completed_unconfirmed` | Wave shows completion for this account without a confirmed award |
| `awarded` | Confirmed awards for the account, including zero |
| `uncertain` | Missing or conflicting assignment evidence, or unresolved outcomes beyond waiting and assignment elsewhere |
| `points.earned` | Sum of confirmed awards. Zero is preserved and no known amounts yields null |
| `points.assigned`, `points.pending` | Separate open-work estimates with base `points` and `weighted_points`. The table shows the weighted estimates |

Counts overlap. For example, a confirmed award counts in both `assigned` and `awarded`. A conflicting GitHub assignment can remain uncertain even when Wave confirms who earned the award.

Both reports accept a wave number or `current`. Each uses the usual `dwave/v1` envelope with `meta.applications.login`, `wave_number` and `window`. NDJSON emits one envelope per row or a single empty array for an empty timeline. Neither report advances the `--changes` baseline. Read `meta.partial` and `meta.warnings` even on exit 0, especially with `--offline` or a tight `--max-requests` cap.

## Checking a wave's awards

`dwave applied --wave 3 --reconcile` (or `--wave current`) uses the selected wave's application window and existing points attribution. Each application gets `reconciliation`, `reconciliation_reason`, and available issue and PR evidence (`evidence_url`, `pr_url`). `meta.applications.reconciliation` reports the wave number, counts by category and total confirmed `points_earned` (null if unknown).

- `awarded` includes explicitly recorded zero-point awards.
- `completed_unconfirmed` requires Wave completion evidence and no confirmed award.
- `open` means assigned work still open on both sources.
- `ambiguous` includes pending applications, work assigned to someone else, uncertain attribution, a different resolution wave and closed issues without completion evidence.

A missing award is a reason to check the sources. It establishes neither entitlement nor a deadline. Activity and reconciliation are reports, so a partial result can still exit 0. Read `meta.partial` and `meta.warnings` in JSON or NDJSON.

### Comparing two saved reports

An award can be recorded or corrected after a wave ends. Save a report now and another later, then compare them:

```sh
dwave applied --wave 3 --reconcile --json > before.json
# later
dwave applied --wave 3 --reconcile --json --fresh > after.json
dwave awards diff before.json after.json
```

```text
Wave 3 · award changes for example-user · 4 unchanged
org/project#7  award recorded  unknown → 0  https://github.com/org/project/issues/7
org/project#9  award corrected  100 → 0  https://github.com/org/project/issues/9
Not confirmed in the second report (this does not show lost points):
  org/project#12  missing  last confirmed 50  https://github.com/org/project/issues/12
```

Save the files as UTF-8. Windows PowerShell 5.1 writes UTF-16 on redirection; use PowerShell 7.4 or later for the example above, or resave the files as UTF-8 before comparing them.

The comparison reads only the two files. It needs no token, cache or network, and leaves the `--changes` baseline alone. Issues are matched by repository and number, whatever their order.

- `data` holds only confirmed changes. Each has a `type`, `repo`, `number`, `from`, `to`, `previous`, `evidence_url` and `pr_url`. `award_recorded` means the first report had no confirmed award: `from` is `null`, and `previous` is its category there or `missing`. `award_corrected` means both reports confirm an award and the points differ. Zero is a real award, and weighted estimates are never used.
- `meta.awards` has the `login`, `wave_number`, `before_as_of`, `after_as_of`, the number of `unchanged` awards and `unresolved`. The last lists issues whose earlier award the second report does not confirm, and issues it no longer lists. Each has `last_confirmed` points (or `null`), a `status` (`missing` or the new category) and a `reason`. They are not evidence of lost points, and they set `meta.partial` with a warning.
- Both files must be complete `--json` reports (not `--ndjson`) for the same account, program and wave. Partial reports, duplicate issues and mismatched scopes are rejected with exit `2`. If a report is partial, run it again with `--fresh` before saving.

Like reconciliation, this is a report: it exits `0` with or without changes, so read `data` and `meta.partial`.
