# Command reference

Run `dwave <command> --help` for full option details on any subcommand.

Issue references (`<ref>`) accept a Wave UUID, `OWNER/REPO#N`, or a GitHub issue URL (`https://github.com/OWNER/REPO/issues/N`).

## Commands

| Command | Description |
|---|---|
| `dwave program show [<slug>]` | Show details for `<slug>` or the active program |
| `dwave program use <slug>` | Persist `<slug>` as `default_program` |
| `dwave waves [--current\|--next\|--number <N>]` | List the program schedule with USD budgets, local dates and a countdown. Select active waves, the next start, or a specific wave number. |
| `dwave repos [--search <text>] [--language <lang>]... [--sort issues\|stars\|forks\|available\|weighted] [--limit <n>] [--page <n>]` | List the program's repositories with open and available issue counts, points left, multipliers, and tags, sorted over every matching repository (default sort `issues`, or closest name match first with `--search`; default limit `20`, max `100`; `--page` walks the rest). See [Repositories](repositories.md). |
| `dwave repos --repo OWNER/REPO --activity --wave <N\|current>` | Summarize observed assignment events in one wave |
| `dwave repos --repo OWNER/REPO --triage --wave <N\|current>` | Report work waiting for assignment, a PR, review or closure in one wave. See [Maintainer follow-up](repositories.md#maintainer-follow-up). |
| `dwave repo inspect OWNER/REPO [--local]` | Inspect public manifest and configuration evidence at the GitHub default-branch commit. Add `--local` to check declared tools on this machine. See [Contribution preparation](repositories.md#contribution-preparation). |
| `dwave repos --health` / `dwave repos --sort merge-speed [--candidates <n>] [--candidates-by <sort>]` | Add GitHub merge health (merged PRs, median and p75 hours to merge, outside authors, closed-unmerged share, open PRs, last merge over 30 days) to the listed page, or rank the top `--candidates` (default `30`) repositories by median merge time; needs a GitHub token, 1 GraphQL request per 20 uncached repositories |
| `dwave issues [filters] [options]` | Query issues (after an implicit refresh when stale); `--github` keeps only GitHub-verified available issues when the filter asks for them, and otherwise annotates rows unless you set `--max-applicants`; `--applicants-wave` counts applicants in one wave. See [Finding issues](issues.md). |
| `dwave issues [filters] --group-by repo` | Count matching issues, points, and weighted points (points × multiplier) per repository over the whole matching set (with `--github`, only confirmed matches) |
| `dwave issues [filters] --all` | Return every matching issue at once (pair with `--ndjson`) |
| `dwave issues [filters] --classify` | Annotate individual rows with task categories and reasons, using issue data already read by the query |
| `dwave sync [--scope <preset>] [filters] [--full] [--explain]` | Populate or refresh the local cache for a scope |
| `dwave issue show <ref> [--github] [--body] [--classify]` | Inspect one issue with labels, weighted points, its verified Drips page, and either the application form or why the application is unavailable. Include the description with `--body`, verify availability with `--github`, and explain task category matches with `--classify`. See [Inspecting one issue](issues.md#inspecting-one-issue). |
| `dwave watch add <ref>... [--note <text>]` | Add one or more issues to the local watchlist |
| `dwave watch rm <ref>...` | Remove one or more issues from the watchlist |
| `dwave watch list` | List watched issues and their notes |
| `dwave watch check [--github]` | Refresh watched issues and report changes since the last snapshot (`--github` checks 100 issues per request). See [Watching issues](watching.md). |
| `dwave watch log [<ref>] [--since <dur>]` | Show snapshot and change history (default `--since 7d`) |
| `dwave watch list --applied` | List watched issues marked with whether you applied to each (see [Applications](applications.md#marking-watched-issues)) |
| `dwave applied [--user <login>] [--since <dur\|date>\|--wave <N\|current>]` | List applications with estimated slot usage, assignments, points and Wave record times. See [Applications](applications.md). |
| `dwave applied --wave <N\|current> --changes [--github]` | Compare assignments, slot usage and optionally linked PRs |
| `dwave applied --wave <N\|current> --timeline` | Inspect [visible applications and assignment events](applications.md#assignment-history) |
| `dwave applied --wave <N\|current> --summary` | Review [counts and points by repository and organization](applications.md#repository-and-organization-totals) |
| `dwave applied --wave <N\|current> --reconcile` | Check reported awards and outstanding work |
| `dwave awards diff <before.json> <after.json>` | Compare two saved reconciliation reports offline (see [Applications](applications.md#comparing-two-saved-reports)) |
| `dwave preset list` | List built-in and saved filter presets with estimated costs |
| `dwave preset save <name> [filters]` | Save a custom filter preset in `config.toml` |
| `dwave preset rm <name>` | Delete a custom preset or hide a built-in preset |
| `dwave cache doctor` | Inspect the existing cache read-only, before any setup or migration. See [Cache](cache.md). |
| `dwave cache rebuild --to <path>` | Recover readable data into a new database and validate it |
| `dwave cache stats` | Show row counts across the local SQLite cache |
| `dwave cache prune [--older-than <dur>]` | Prune cached entries older than `<dur>` (default `30d`) |
| `dwave config get <key>` | Read a configuration setting. See [Configuration](configuration.md). |
| `dwave config set <key> <value>` | Validate and persist a configuration setting |
| `dwave completions <bash\|powershell>` | Print a shell completion script. See [Shell completions](#shell-completions). |

## Global options

| Option | Env / Notes |
|---|---|
| `--program <slug>` | Override `default_program` for one invocation (positional `<slug>` on `program show` takes precedence) |
| `--json` | Emit a single `dwave/v1` JSON envelope (conflicts with `--ndjson`); see [JSON output](json-output.md) |
| `--ndjson` | Stream one `dwave/v1` JSON envelope per record (`data` is a one-element array; an empty result is one envelope with `data: []`) |
| `--db <path>` | Override the SQLite cache path (`DWAVE_DB` env var, else platform data dir) |
| `--config <path>` | Override the TOML config path (`DWAVE_CONFIG` env var, else platform config dir) |
| `-v`, `--verbose` | Print request, retry, `304` unchanged, and byte metrics to `stderr` |
| `--no-color` | Disable ANSI color in human output (also respects `NO_COLOR`) |
| `--fresh` | Bypass TTLs and refresh requested data (conflicts with `--offline`) |
| `--offline` | Serve strictly from the local cache without network requests |
| `--max-requests <n>` | Override the per-invocation HTTP request cap (`>= 1`, includes retries and GitHub calls). An explicit value is a strict cap; without it, a first full sync larger than the default budget raises it by itself (see [Scoped sync](issues.md#execution-modes)) |

To isolate a run (a scratch cache, CI, or an agent sandbox), set `--db` / `DWAVE_DB` and `--config` / `DWAVE_CONFIG` to scratch paths; there is no need to override `HOME`.

## Shell completions

`dwave completions bash` and `dwave completions powershell` print a script that completes commands and options with Tab. The script is generated from the same definitions as `--help`, so if you save it to a file, regenerate it after upgrading `dwave`. The command works offline, prints only the script (even with `--json`), and does not read your configuration, open the cache, or change your shell profile.

To load completions for the current session only, run the line for your shell:

```bash
eval "$(dwave completions bash)"
```

```powershell
dwave completions powershell | Out-String | Invoke-Expression
```

To load them in every session, add the same line to `~/.bashrc` or to the file that `$PROFILE` names in PowerShell.

Values such as repositories, users, issues and presets are not suggested. The PowerShell script stops at the first option when it works out the current command, so put global options after the command there: `dwave repos --program stellar --tri` completes, `dwave --program stellar repos --tri` does not. It also does not suggest fixed values such as those of `--sort`; the Bash script does.

## Wave schedule

The `dwave waves` table has the columns `WAVE`, `STATUS`, `BUDGET`, `START`, `END`, and `WHEN`. `START` and `END` are in the machine's local time zone as `YYYY-MM-DD Ddd HH:MM ±HH:MM` (each date carries its own offset, so rows on either side of a daylight-saving change can differ). `WHEN` says where now falls: `starts in …`, `ends in …`, `started … ago`, or `ended … ago` (rounded down to `Nd Hh`, `Hh Mm`, `Mm`, or `<1m`), or `-` when neither date is known. A footer names the current local offset. `--json` and `--ndjson` keep Wave's raw UTC `startDate` and `endDate`. When no wave is active, `waves --current` prints `No matching waves`.

Between rounds, use `dwave waves --next` to see the earliest future start. It includes ties, skips ended or cancelled waves and invalid dates, and accepts a missing end date. Use `dwave waves --number 12` to look up a positive wave number regardless of status. Choose one selector at a time. All three use the same cached schedule. They leave `issues` and `repos` scoped to the selected program, so a preview list can change before the wave opens.
