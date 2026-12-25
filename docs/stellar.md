# Stellar contributor and maintainer walkthrough

This example uses the public [RevenantLabs/RevyHub repository](https://github.com/RevenantLabs/RevyHub) and the [Stellar Wave program](https://www.drips.network/wave/stellar). Issue availability and counts will change. The historical issue below gives you a stable reference for verifying the commands. The CLI is an unofficial, read-only client for GitHub and Wave. The Wave API is undocumented and may change.

## 1. Start with a separate cache

Run the examples in a dedicated shell. If your installed CLI predates these commands, build a checkout containing them with `cargo build --locked -p dwave` and use `./target/debug/dwave` (Windows `./target/debug/dwave.exe`) in place of `dwave`.

```sh
scratch=$(mktemp -d)
export DWAVE_DB="$scratch/cache.sqlite"
export DWAVE_CONFIG="$scratch/config.toml"
```

In PowerShell, use the following instead.

```powershell
$scratch = Join-Path ([System.IO.Path]::GetTempPath()) ('dwave-example-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $scratch | Out-Null
$env:DWAVE_DB = Join-Path $scratch 'cache.sqlite'
$env:DWAVE_CONFIG = Join-Path $scratch 'config.toml'
```

Use a [GitHub token](github.md) for batched issue evidence, resolved from the supported environment variables or `gh auth login`. Repository inspection uses `GITHUB_TOKEN` or `GH_TOKEN` when set, and anonymous REST otherwise. An explicit `--max-requests` caps each run, including retries. Read `meta.requests` and `meta.warnings` on JSON output. Use `--offline` to read cached data with zero HTTP requests. Review report output before sharing it. It can contain public GitHub usernames or issue text and, when requested, a local tool inventory. Keep tokens and private account or machine data out of examples and bug reports.

## 2. Find and verify a task

```sh
dwave --program stellar waves --current
dwave --program stellar --json --max-requests 15 repos --search RevyHub --limit 5
dwave --program stellar --json --max-requests 15 issues --repo RevenantLabs/RevyHub --preset unassigned --github --classify --limit 5
```

The first command shows the active wave and its schedule when there is one. In the issue results, `classification` gives suggested categories and reasons. `github.available` on each returned row gives GitHub's availability verdict. Compare `meta.github_check` with `meta.partial` before trusting the result count, and follow `wave_url` for a candidate's current Wave record. An empty complete listing may simply mean there is no available work today. If results are partial, read the warnings and retry within a suitable budget. If the repository search misses your repository, try its exact name with `issues --repo`.

For a repeatable contrast, inspect a known closed issue by its Wave UUID. This is [RevyHub #352 on GitHub](https://github.com/RevenantLabs/RevyHub/issues/352) and its [Stellar Wave issue page](https://www.drips.network/wave/stellar/issues/802acc9e-be30-4e24-8507-4a6042038770).

```sh
dwave --program stellar --json --max-requests 15 issue show 802acc9e-be30-4e24-8507-4a6042038770 --github --classify
```

Look for `gitHubIssueNumber: 352`, `github.state: "closed"`, and `github.available: false`. For example, `classification` can include `{"category":"contract","reasons":["label: soroban"]}` alongside a `docs` match based on the description. Read the reasons and confirm the scope in the issue. The human view explains closure, while JSON can retain `apply_url` for compatibility. Verify on GitHub and Wave before applying to an open candidate.

## 3. Read the repository evidence and check your tools

```sh
dwave --json --max-requests 20 repo inspect RevenantLabs/RevyHub
dwave --json --max-requests 20 repo inspect RevenantLabs/RevyHub --local
dwave --offline --json repo inspect RevenantLabs/RevyHub
```

Start with `data.commit`, `data.files`, and `data.evidence`. For example, at commit `4ab68e7714d10112a000f9e1f5b3fc4013155fdb`, `package.json` supplies `@stellar/stellar-sdk` with `^13.3.0` and `npm run test`. `package-lock.json` identifies npm. At that revision, the bounded scan returned a 16-file sample and `data.truncated: true`. Your run pins the default-branch commit it actually sees, so compare the cited files at that commit. [Example manifest](https://github.com/RevenantLabs/RevyHub/blob/4ab68e7714d10112a000f9e1f5b3fc4013155fdb/package.json).

With `--local`, match each `checks` entry to a requirement and its source path. For example, Node 22 yields `mismatch` against a workflow that specifies Node 24. If a version or target is missing, mismatched or unknown, check the project's contribution guide for that part of the repository. Review listed commands before deciding which verification to run. When the scan is incomplete, expand your review to files outside `data.files` as needed. An offline cache miss requires a successful online inspection before a repeat offline read can return repository evidence. [RevyHub contribution guide](https://github.com/RevenantLabs/RevyHub/blob/main/CONTRIBUTING.md).

## 4. Track an issue locally

```sh
dwave --program stellar watch add 802acc9e-be30-4e24-8507-4a6042038770 --note 'Walkthrough example'
dwave --program stellar --json --max-requests 15 watch check --github
dwave --program stellar watch log 802acc9e-be30-4e24-8507-4a6042038770
```

A complete first check seeds a local watch baseline. An already closed historical issue may yield no new events. To follow active work, add the verified reference you picked in step 2. Exit code `10` signals confirmed changes. Check `meta.partial` even on that exit code. If GitHub evidence is missing, retry after checking token access and the warnings. The watch stays in this shell's scratch database. [Watching issues](watching.md).

## 5. Run the maintainer report

```sh
dwave --program stellar --json --max-requests 20 repos --repo RevenantLabs/RevyHub --triage --wave current
dwave --program stellar --json --max-requests 20 repos --repo RevenantLabs/RevyHub --triage --wave 8
```

Use `--wave current` during a wave. The numbered report also works between rounds. For the current wave, read `data.seconds_remaining`, `data.due_soon`, and `data.counts`, then follow each issue's `github_url` and `wave_url` to the evidence. A PR marked `changes_requested` needs follow-up with its author. `review_required` signals review work, `no_decision` means GitHub reports no review decision, and `unknown` requires checking the PR directly. In the Wave 8 report, issue #352 had `applications: "current"` and `group: "closed_unconfirmed"`. Its visible applications fell in that wave and GitHub now shows the issue closed. Follow both issue links when closure and completion evidence differ.

If the report is partial, use `data.listing_as_of`, each issue's `observed_at`, and `meta.warnings` to identify the coverage gap. Check access for an uncached GitHub history, or rerun without `--fresh` after a budget stop to reuse stored evidence and continue with the issues that are left. Between rounds, check `waves --next` for the schedule and use an explicit historical wave number for comparison. [Maintainer follow-up](repositories.md#maintainer-follow-up).
