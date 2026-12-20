# Watching issues

`dwave watch` keeps a local watchlist of issues and reports what changed since the last check, and `dwave issues --new-since-last` reports issues that newly match a query. Both run on demand; schedule them yourself (see [Scheduled jobs](#scheduled-jobs)).

```sh
dwave watch add 'owner/repo#123' --note 'Good candidate'
dwave watch list
dwave watch check --github --json
dwave watch log 'owner/repo#123' --since 7d
dwave watch rm 'owner/repo#123'
```

## Watch events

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

## Baselines

The first successful `watch check` for an issue seeds its baseline snapshot without emitting changes. Similarly, `issues --new-since-last` seeds its baseline on the first complete run (returning no items) and delivers newly seen matches on subsequent runs, retaining any matches not yet delivered across pages. Seeding a program-wide scope is heavy: `issues --preset untouched --new-since-last` took about 40 requests (~11 MB) on a fresh cache, then about 3 requests (~0.7 MB) per run afterwards. Add `--repo OWNER/REPO` for a narrow watch that seeds in a few requests, or give the seeding run a larger `--max-requests` if needed.

## Scheduled jobs

Watch checks run on demand; invoke `dwave` from `cron`, `launchd`, or CI and handle exit code `10` explicitly (see [Exit codes](json-output.md#exit-codes); the `if` condition below is safe under `set -e`):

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
