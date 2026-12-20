# Cache

`dwave` caches Wave and GitHub data, and keeps your watchlist, notes, snapshots and baselines, in one SQLite database (see [Configuration](configuration.md) for its location).

- `dwave cache stats` shows row counts across the cache.
- `dwave cache prune [--older-than <dur>]` prunes cached entries older than `<dur>` (default `30d`). This includes `--new-since-last` baselines last observed before then, together with their undelivered matches; the next complete query seeds a fresh baseline.
- `dwave cache doctor` and `dwave cache rebuild` inspect and recover a damaged cache, as described below.

## Inspecting and recovering the cache

```sh
dwave --db cache.db cache doctor --json
dwave --db cache.db cache rebuild --to recovered.db
dwave --db recovered.db cache doctor
dwave --db recovered.db watch list --offline
```

Doctor returns `status` (`healthy`, `missing`, `inaccessible`, `busy`, `corrupt` or `unsupported`), `schema_version` and `problems`. It never initializes or migrates the source. SQLite reads a consistent snapshot including committed WAL entries and may maintain coordination files. Keep the original database and its sidecars together. Stop writers before switching databases.

Rebuild needs a recognized source and a new filename in an existing directory. Use a private directory under a trusted path because the output may contain personal notes and history. On Unix, rebuild refuses a destination directory writable by the group or others. It copies readable rows, including watches, notes, snapshots, discovery history and application baselines, to the current schema. It checks the result and leaves your configured path unchanged. Review `recovered` counts, `source_issues`, `skipped`, `partial`, `schema_version` and `destination` in the single JSON or NDJSON envelope. A partial recovery may omit damaged records or incomplete listing scopes. Keep the source and inspect the recovered file before using it. After a failed write, retry with another new filename.

An unhealthy doctor status or a partial rebuild exits `1` (see [Exit codes](json-output.md#exit-codes)).
