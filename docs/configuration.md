# Configuration

`dwave` stores configuration in TOML (`config.toml` in the platform config directory, e.g. `~/Library/Application Support/dwave/config.toml` on macOS or `~/.config/dwave/config.toml` on Linux) and cache data in SQLite (`dwave.db` in the platform data directory).

Override either path for one run with `--config <path>` / `DWAVE_CONFIG` and `--db <path>` / `DWAVE_DB`. To isolate a run (a scratch cache, CI, or an agent sandbox), point both at scratch paths; there is no need to override `HOME`.

Read and change settings with `dwave config get <key>` and `dwave config set <key> <value>`, which validates the value before saving it. Edits through a symbolic link update the target configuration. A dangling configuration link must be repaired before an edit.

## Configuration keys

Durations accept `<n>s`, `<n>m`, `<n>h`, `<n>d`, or `<n>w`.

| Key | Default | Meaning |
|---|---|---|
| `default_program` | `"stellar"` | Default Wave program slug |
| `program_ttl` | `"7d"` | Cache TTL for program metadata |
| `waves_ttl` | `"6h"` | Cache TTL for wave listings |
| `listing_ttl` | `"10m"` | Cache TTL for issue query scopes |
| `issue_ttl` | `"5m"` | Cache TTL for single-issue refreshes (`issue show`, `watch check`) |
| `github_ttl` | `"30m"` | Cache TTL for each issue's GitHub status (`--github`) |
| `health_ttl` | `"12h"` | Cache TTL for each repository's GitHub merge health (`repos --health`, `--sort merge-speed`) |
| `overlap` | `"10m"` | Lookback overlap for incremental `updatedAt` syncs |
| `full_interval` | `"24h"` | Interval for automatic full resyncs when within request budget |
| `max_requests` | `50` | Default per-invocation HTTP request budget |
| `wave_rate` | `2.0` | Token-bucket rate limit (requests/sec) for `wave-api.drips.network` |
| `wave_burst` | `4` | Token-bucket burst size for `wave-api.drips.network` |
| `high_value_min_points` | `200` | Minimum points used by the built-in `high-value` preset |
| `hidden_presets` | `[]` | Built-in preset names hidden by `dwave preset rm` |

## GitHub token

GitHub features (`--github`, `repos --health`, `--activity`, `applied`, `--exclude-applied`) use the first nonempty value from `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth token --hostname github.com` (so `gh auth login` is enough). See [GitHub cross-checking](github.md) for what works without a token and what it costs.
