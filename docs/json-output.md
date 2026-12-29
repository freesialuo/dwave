# JSON output and exit codes

Use `--json` or `--ndjson` when a script or another program reads `dwave`'s output, and check the exit code as described [below](#exit-codes).

## The `dwave/v1` envelope

Passing `--json` outputs a single JSON document. `--ndjson` emits one envelope per record for array views, each with that record alone in a one-element `data` array; an empty array view emits a single envelope with `data: []`, and other views emit one envelope as with `--json`:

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

Always inspect `meta.partial`, `meta.as_of`, and `meta.warnings` before treating results as complete.

## Issue records

`dwave issues` records are Wave's issue records with added fields. With `--has-pr`, `dwave_has_pr` is `true` on an issue whose `prLink` is null although Wave counts it as having a PR, and absent otherwise (see [Execution modes](issues.md#execution-modes)).

## Repository records

`dwave repos` records are Wave's program-repository records with added fields. `dwave_available` is `{"issues", "points", "weighted_points", "as_of"}` for the repository's available issues (open, unassigned, no Wave PR link), or `null` while that scope is not completely synced. `page.total` is the number of repositories sorted. `dwave waves` records keep Wave's UTC `startDate` and `endDate`.

`dwave repos` records also carry `dwave_authorship`: `{"issues", "top_author", "top_author_issues", "top_author_share", "authors", "similar_titles", "similar_share", "sample_title", "farm"}` over the same available issues (shares are fractions rounded to 3 decimals; `farm` is the [issue farm](repositories.md#issue-farms) flag), or `null` while that scope is not completely synced.

With `--health` or `--sort merge-speed`, `dwave repos` records also gain `dwave_health`, or `null` while health is unknown: `{"as_of", "window_days", "merged_prs", "merged_prs_capped", "median_merge_hours", "p75_merge_hours", "outside_authors", "closed_unmerged_prs", "closed_unmerged_capped", "closed_unmerged_share", "open_prs", "last_merged_at", "primary_language", "archived", "owner", "healthy"}`. Hours have one decimal place, the share three, and `median_merge_hours`, `p75_merge_hours`, `closed_unmerged_share`, and `last_merged_at` are `null` when nothing in the sample supplies them. `healthy` is evaluated when the command runs. `meta.health_check` is `{"repos", "cached", "fetched", "stale", "unavailable", "requests", "batch_size", "authenticated"}` (`authenticated` is `null` when the cache answered everything), plus `candidates: {"order", "limit", "ranked", "matching"}` for `--sort merge-speed`.

## Explain plans

With `--explain`, `data` is the plan. `estimated_requests` is the page requests of a full sync of the scope (or of an uncached passthrough listing), not the cost of the next run. Explain-only fields, omitted when they do not apply:

- `estimate_basis`: where the size comes from: `probe` (a stored probe within `listing_ttl` that the next full sync reuses), `scope` (the probe of this scope's last full sync, or an expired one), `listing` (a cached page listing with the same filters), or `upper_bound` (a broader cached scope, so the size is an upper bound).
- `estimated_issues`: the issue total behind the size.
- `next_run`: `{"requests", "bound", "program", "repo_lookup", "probe", "pages"}`, the requests the next run would make in all and by kind; `bound` is `exact`, `about`, `at_most`, `at_least`, or `unknown` (then `requests` and `pages` are `null`).
- `measured`: `{"requests", "program", "repo_lookup", "probe"}`, what this explain itself fetched and stored (`program` and `probe` are booleans).
- With `--applicants-wave`, `measured.schedule` is `true` when this explain fetched and stored the wave schedule to resolve the window, `false` when it fetched only the program record, and omitted when resolving the window made no request. `next_run.schedule` is the minimum number of schedule requests (0 or 1) before the size of a new schedule is known. Wave schedules spanning multiple pages consume one request per page. An interrupted schedule is partial, including offline, and the next normal run continues it. `measured.requests` and `next_run.requests` include them.
- `suggested_max_requests`: a `--max-requests` value that lets the next run finish its sync when the current budget does not.
- `auto_max_requests`: the budget the next run raises itself to for a first (or resumed) full sync that does not fit the default one (only without `--max-requests`).
- `next_run.github` (with `--github`): `{"requests", "bound", "issues", "cached", "authenticated", "batch_size"}`, the GitHub requests the run would make (`bound` as above; `issues` is `null` when the matching issues are not cached yet), the issues whose status is already cached, whether a token is available, and the issues per request.

## Issue links

When dwave can verify program membership and the issue UUID, `issue show` and individual `issues` records include `wave_url` for details and `apply_url` for the application form, even when the issue is closed or Wave records completion (human output then says why the application is unavailable). Grouped rows omit both. These fields are optional even on success and say nothing about eligibility.

`issue snapshot` returns one `data` object with `kind: "issue_snapshot"`, the selected scope and separate timestamps for the export and its evidence. See [Save an issue snapshot](applications.md#save-an-issue-snapshot) for the coverage fields and examples.

With `issues --classify` or `issue show --classify`, each issue gains `classification`, an array of `{category, reasons}` objects. `category` is `contract`, `integration`, `frontend`, `test`, `docs`, or `unknown`. `reasons` is a list of strings based on that issue's own labels, title, and available description. See [Task categories](issues.md#task-categories).

## GitHub fields

With `issues --github --applicants-wave`, `meta.applicants_wave` records the resolved `number`, inclusive `since` and exclusive `until`, even for groups and empty results. Read `github.wave_applications` for the selected window. It has the same shape as the all-history `github.applications`, which remains unchanged. Missing means unknown and `truncated: true` makes the count a lower bound. With `--max-applicants`, see `meta.github_check.applicants.unknown` for unresolved limits. Without a limit, `meta.github_check.incomplete_wave_histories` (omitted when zero) counts listed issues whose window history is missing or truncated; any such issue also sets `meta.partial` and adds a warning.

With `--github`, each issue gains `github` and `github_as_of`. `github` is `null` when the check failed (see the warnings) or when there is definitively nothing to check, which `github_missing: true` (omitted otherwise) marks; otherwise it holds `state`, `assignees`, `linked_prs` (the 0.3.1 list built from timeline events alone, excluding PRs since unlinked), and the fields below. Use `prs` to include PRs that appear only in GitHub's list of closing PRs.

- `prs`: `[{"url", "state", "draft", "closes", "claims"}]`, with `state` one of `open`, `closed`, `merged`, or `unknown`, `closes` `true`, `false`, or `null` (unknown), and `claims` true when the PR takes the issue. This field is `null` in older records and when REST confirms an issue is closed or assigned but cannot read its PRs (`truncated: true`).
- `available`: `true`, `false`, or `null` when GitHub did not settle it (the check of this issue is incomplete, see the warnings; never read `null` as available) or for a record stored before availability was derived.
- `taken_by`: `closed`, `assignee`, `closing_pr`, `referencing_pr`, or `null`.
- `truncated` is `true` when the GraphQL check finds more than 100 timeline link events or more than 25 closing PRs (the REST fallback reads the whole timeline). Older cache entries at the closing-link limit also have uncertain coverage. `truncated` is also `true` when REST could not read the PRs (`prs: null`). Otherwise the field is omitted.

`issues --github` also adds `meta.github_check` when it checked at least one issue: `filtered` (GitHub decided which rows stay), `scope` (`matching`, `listed`, or `new`), `issues` (handed to the check), `verified`, `taken`, `taken_by` (`{"closed", "assignee", "closing_pr", "referencing_pr"}`), `removed`, `missing` (GitHub definitively has no such issue, see [verify mode](github.md)), `unverified` (status unknown this time, or not reached by the budget), and `unchecked` (left for later pages); `issues` is always `verified + missing + unverified + unchecked`. In verify mode `page.total` counts confirmed issues, or repositories containing them with `--group-by repo`. For a multi-page discovery queue it includes candidates from other pages.

Fields for applicant history (`github.applications`), Wave drift (`github_drift`), and applications (`dwave applied`) are described with those features in [GitHub cross-checking](github.md) and [Applications](applications.md).

## Maintainer and contribution reports

Both reports use an object as `data` in JSON and in the single NDJSON envelope. Check `meta.partial`, `meta.warnings`, `meta.as_of` and `meta.requests` in both formats.

- `repo inspect` reports `repo`, `status` (`inspected`, `empty` or `unavailable`), `branch`, `commit`, `files`, `matched_files`, and `truncated`. `evidence` entries have `kind`, `name`, `value` and `path`. `requirements` entries give `tool`, `version` and `path`. `checks` adds `status` (`satisfied`, `missing`, `mismatch`, `unknown` or `unchecked`) and `installed` where available. See [Contribution preparation](repositories.md#contribution-preparation).
- `repos --triage` reports `repo`, `wave_number`, `start_date`, `end_date`, `listing_as_of`, coverage (`listed_issues`, `excluded_issues`, `skipped_issues`, `verified_issues`, `observed_issues`), `requests`, `seconds_remaining`, `ended`, `deadline_window_seconds`, `due_soon`, grouped `counts`, and individual `issues`. Each issue has a `group` (`awaiting_assignment`, `assigned_no_pr`, `open_pr`, `merged_unclosed`, `completed`, `closed_unconfirmed`, `no_applications`, `prior_only`, `applied_later` or `unknown`), `applications` (`current`, `prior_only`, `applied_later`, `none` or `unknown`), issue links, and the Wave `title` as listed, which is `null` when the listing has none. `applied_later` means no application in the wave and at least one after its end, with or without earlier ones. `completed` describes the issue as observed: `resolved_wave_number` (the wave that resolved it) and `completed_at` can point to a later wave, and each is `null` when Wave does not report it. `first_application_at`, `first_assignment_at`, `wait_seconds`, `carryover`, `revoked`, `reassigned`, `due_soon`, and `observed_at` give time and assignment context. `comments_complete`, `timeline_complete`, and `links_complete` give coverage for the row. The `prs` entries give `url`, `state`, `closes` (whether merging the PR closes the issue) and `review` (`draft`, `changes_requested`, `review_required`, `approved`, `no_decision` when GitHub reports none, `unknown` when it was not read, or `null` for a PR whose state is other than open). `prs`, `assignees` and `github_state` are `null` when the issue's GitHub status was not read. An empty `prs` array means no linked PR was found. See [Maintainer follow-up](repositories.md#maintainer-follow-up).

## Exit codes

| Exit Code | Meaning |
|---|---|
| `0` | Success (for `applied --changes`, `watch check` and `issues --new-since-last`: complete check with no changes) |
| `10` | Confirmed changes found (`applied --changes`, `watch check` or `issues --new-since-last`, even when `meta.partial` is `true`) |
| `1` | Runtime error, unhealthy doctor status, partial rebuild, or a partial `applied --changes` / `watch check` / `--new-since-last` run with no confirmed changes |
| `2` | CLI usage or validation error |

Handle exit code `10` before treating a nonzero exit as an error. [Watching issues](watching.md#scheduled-jobs) shows a scheduled job that does this.
