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
- `points_changed` (`from`, `to`, including fractional base points)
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

### PowerShell and Task Scheduler

This recipe keeps the script, a dedicated cache and the output in one directory. It needs PowerShell 7.4 or later, which writes a program's redirected output to a file unchanged; Windows PowerShell 5.1 re-encodes it. Tested with PowerShell 7.6.11 on Windows.

First seed the watchlist by hand. Replace `owner/repo#123` with the issue to watch:

```powershell
$dir = Join-Path $env:LOCALAPPDATA 'dwave watch'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$db = Join-Path $dir 'watch.sqlite'
dwave --db "$db" --max-requests 15 watch add 'owner/repo#123'
dwave --db "$db" --max-requests 15 watch check --github
```

The first successful check records the [baseline](#baselines) and exits `0` without reporting changes, so later runs report only what changed since then. If it warns about missing evidence, fix the cause and repeat it before scheduling.

Save this script as `dwave-watch.ps1` in the same directory. It finds the cache through `$PSScriptRoot`, so the scheduler's working directory does not matter:

```powershell
#Requires -Version 7.4
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false # exit code 10 is not an error

$db = Join-Path $PSScriptRoot 'watch.sqlite'
$json = Join-Path $PSScriptRoot 'watch-changes.json'
$log = Join-Path $PSScriptRoot 'watch-diagnostics.log'

# Drop the previous result first, so a failed run cannot be mistaken for it.
foreach ($file in $json, $log) {
    if (Test-Path -LiteralPath $file) { Remove-Item -LiteralPath $file }
}

# Use the program itself, not npm's dwave.ps1 wrapper, which re-encodes output.
$dwave = (Get-Command dwave -CommandType Application -TotalCount 1).Source
& $dwave --db "$db" --max-requests 15 --json watch check --github > $json 2> $log
$status = $LASTEXITCODE

try { $result = Get-Content -Raw -LiteralPath $json | ConvertFrom-Json } catch { $result = $null }
if ($result.schema -ne 'dwave/v1') {
    Remove-Item -LiteralPath $json
    Add-Content -LiteralPath $log "Watch check returned no valid JSON (exit $status)"
    if ($status -in 0, 10) { $status = 1 }
} else {
    # JSON output carries warnings in meta.warnings, not on stderr.
    $warnings = @($result.meta.warnings)
    if ($result.meta.partial) { $warnings = @('Partial result: some evidence is missing') + $warnings }
    foreach ($warning in $warnings) {
        Write-Warning $warning
        Add-Content -LiteralPath $log "warning: $warning"
    }
}

switch ($status) {
    0 { 'No changes' }
    10 { "$(@($result.data).Count) confirmed change(s); inspect $json" }
    default { "Watch check failed ($status); inspect $log" }
}
exit $status
```

Raise `--max-requests` for a longer watchlist. A run that reaches the cap is partial, but any changes it confirmed are still in `watch-changes.json` and it still exits `10`. Each run replaces that file; `dwave --db "$db" watch log` shows earlier changes.

In Task Scheduler, create a task with a **Start a program** action, using full paths:

- Program: `C:\Program Files\PowerShell\7\pwsh.exe`
- Arguments: `-NoProfile -NonInteractive -File "C:\Users\you\AppData\Local\dwave watch\dwave-watch.ps1"`

Run it as the user who seeded the watchlist, so that `dwave` is on `PATH`. Do not put a token in the script or the task: `dwave` finds one as described in [GitHub integration](github.md). **Last Run Result** shows the script's exit code: `0x0` for no changes, `0xA` (10) for confirmed changes, even with partial evidence, and `0x1` for a failed check or a partial one that confirmed nothing. Any other value is also a failure.
