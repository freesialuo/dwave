---
name: dwave
description: Find and inspect Drips Wave issues and track watched issues using the unofficial dwave CLI.
---

# Drips Wave issues

Use this skill when asked to discover or triage Drips Wave issues, or to check a local watchlist. `dwave` is an unofficial, read-only client; it cannot apply or comment for the user.

Check that `dwave` is installed (`dwave --version`). To isolate a run, point `--db` / `DWAVE_DB` and `--config` / `DWAVE_CONFIG` at scratch paths; do not override `HOME`. If missing, install with `npm install -g @freesialuo/dwave` (Node.js 22+) or `cargo install --path crates/dwave` from `https://github.com/freesialuo/dwave`. Consult `dwave --help` or `dwave <command> --help` if needed. Use `--json` for commands whose output you interpret, and report errors or incomplete/stale results rather than treating them as complete.

Prefer cached results where practical. Use `--explain` before expensive queries (it makes no requests, so it shows a `--repo` as pushed only after `repos` or an earlier query cached that repo's ID), narrow searches with `--repo` or presets before raising `--max-requests`, and do not loop `--fresh`. Watch checks are on demand, not push notifications.

Cost: `untouched` lists in one page, but presets with local filters (`unassigned`, `high-value`, `open-pending-0`) and `--new-since-last` sync roughly 25–40 pages program-wide on a fresh cache (Stellar). A single `--repo OWNER/REPO` makes any preset about 2–3 requests, so discover repositories with `dwave repos` first (`repos --search` uses Wave’s fuzzy repository search). For issues, `--search` matches a case-insensitive substring of the title. For program-wide paged searches, `page.total_exact: false` means only the confirmed matches have been counted. On a partial response, check the warnings even when `page.next_page` is null. Multiple different `--repo` values fall back to the expensive program-wide scope; query one repo at a time. If a budget error suggests `--max-requests N`, rerun once with it or narrow with `--repo`.

Program-wide questions ("which repositories…", "how many issues per repository…") never need a script or `curl`:
1. **Repositories:** `repos --limit 100 --page N` lists every repository (Stellar: 930, so 10 pages at 1 request each). Follow `page.next_page` until it is `null`. Records include `pointsMultiplier`, `pointsRemaining`, `issueCount`, and `repo.tags`. `waves` shows each wave's `budgetUSD`.
2. **Per-repository counts:** `issues --preset unassigned --group-by repo` returns one `{repo, repo_id, issues, points, weighted_points}` row per repository over the whole matching set (weighted = points × multiplier). It shares its cache scope with `sync --scope unassigned` (about 26 requests on a fresh Stellar cache, then 0 while fresh). Check `--explain` first: it reports the estimated requests, whether the cache is fresh, what the next run fetches, and the budget. Use `--all --ndjson` instead of looping `--page` when you need every matching issue.
3. **Drill in:** `issues --preset unassigned --repo OWNER/REPO` reuses the same synced scope at no extra cost.

Wave data is a snapshot. A missing Wave PR link does not establish that no PR exists: in a sample, about 4–6% of Wave "no PR" issues already had an open closing PR on GitHub. Verify candidates with `--github` (`issue show REF --github`) and present the result with `meta.as_of`, `meta.partial`, and any warnings. The public API exposes no applications (pending counts are always 0), so `--pending`, `--never-applied`, `untouched`, and `open-pending-0` cannot detect applicants; never claim an issue has no applicants. Verify availability on Wave and GitHub before recommending that someone apply.

## Recipes

```sh
dwave --json waves --current
dwave --json preset list
dwave --json repos --search wallet --language Rust
dwave --json repos --limit 100 --page 2
dwave --json issues --preset unassigned --group-by repo --explain
dwave --json sync --scope unassigned
dwave --json issues --preset unassigned --group-by repo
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

Replace example references with actual values. Typical flow: `repos` (paged) or `issues --group-by repo` to pick a repository, `issues --repo ... --preset untouched`, then `issue show ... --github` on candidates. Use `--offline` for cached reads and `--fresh` only when a refresh is needed.

For `watch check` and `issues --new-since-last`, exit `10` means confirmed changes (even if `meta.partial` is `true`), `0` means a complete check with no changes, `1` means an error or a partial check without confirmed changes, and `2` means a usage error. Always inspect `meta.partial` and `meta.warnings`. Summarize observed changes without claiming an application or other write was made.

The first successful `watch check` for an issue records its baseline; `issues --new-since-last` seeds its baseline on the first complete run (program-wide this costs about 40 requests / 11 MB, then about 3 per run; seed with `--repo OWNER/REPO` to keep it to a few requests, or pass a larger `--max-requests` once). Use `watch check` without `--github` to check only Wave, and `watch rm REF` when asked to stop tracking an issue.

Resolving an uncached `owner/repo#N` or GitHub issue URL may perform a public GitHub title lookup even without `--github`; matching against Wave still requires an exact repository and issue number match. `--offline` suppresses that lookup. GitHub timeline PR signals may include references that do not close the issue, and visibility depends on token permissions.
