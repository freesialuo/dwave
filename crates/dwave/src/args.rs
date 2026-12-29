use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use std::{path::PathBuf, time::Duration};
use wave_core::{
    config::{parse_duration, validate_filter},
    engine::Freshness,
    filter::{Bounds, Filter, Sort},
    repos::RepoOrder,
};

#[derive(Parser)]
#[command(version, about = "Find and track issues on Drips Wave")]
pub struct Cli {
    /// Wave program slug. Defaults to default_program in config.
    #[arg(global = true, long, value_name = "SLUG")]
    pub program: Option<String>,

    /// Write a dwave/v1 JSON envelope.
    #[arg(global = true, long, conflicts_with = "ndjson")]
    pub json: bool,

    /// Write one dwave/v1 JSON envelope per output record.
    #[arg(global = true, long)]
    pub ndjson: bool,

    /// Override the SQLite cache path.
    #[arg(global = true, long, env = "DWAVE_DB", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub db: Option<PathBuf>,

    /// Override the TOML configuration path.
    #[arg(global = true, long, env = "DWAVE_CONFIG", value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
    pub config: Option<PathBuf>,

    /// Show request metrics on stderr.
    #[arg(global = true, short = 'v', long, action = ArgAction::Count)]
    pub verbose: u8,

    /// Disable ANSI color in human output.
    #[arg(global = true, long)]
    pub no_color: bool,

    /// Refresh the requested data regardless of the TTL.
    #[arg(global = true, long, conflicts_with = "offline")]
    fresh: bool,

    /// Read from the local cache without making requests.
    #[arg(global = true, long)]
    offline: bool,

    /// Cap requests, including retries and GitHub requests.
    #[arg(global = true, long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_requests: Option<u32>,

    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    pub fn freshness(&self) -> Freshness {
        if self.offline {
            Freshness::Offline
        } else if self.fresh {
            Freshness::Fresh
        } else {
            Freshness::Default
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Show or change the selected Wave program.
    #[command(subcommand)]
    Program(ProgramCommand),
    /// List the program's wave schedule with local dates and a countdown (--json keeps UTC).
    /// These filters select schedule records only and do not scope issue queries.
    Waves(WavesArgs),
    /// Find repositories in the selected program to pass to `issues --repo`.
    #[command(after_help = REPOS_COLUMNS)]
    Repos(ReposArgs),
    /// Check a public GitHub repository's stack and development requirements.
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Refresh the cache for a query scope.
    Sync(SyncArgs),
    /// List issues in the selected program.
    Issues(IssuesArgs),
    /// Inspect an issue by reference.
    #[command(subcommand)]
    Issue(IssueCommand),
    /// Manage the watchlist and its change history.
    #[command(subcommand)]
    Watch(WatchCommand),
    /// List the GitHub issues you applied to through Drips Wave, with
    /// estimated slot usage, assignments and points.
    #[command(after_help = APPLIED_HELP)]
    Applied(AppliedArgs),
    /// Work with saved award reports.
    #[command(subcommand)]
    Awards(AwardsCommand),
    /// List, save, or hide named filters.
    #[command(subcommand)]
    Preset(PresetCommand),
    /// Inspect or prune the local cache.
    #[command(subcommand)]
    Cache(CacheCommand),
    /// Read or update configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Print a shell completion script to stdout, to save or source yourself.
    Completions { shell: CompletionShell },
}

/// The shells whose generated scripts are tested and documented.
#[derive(Clone, Copy, ValueEnum)]
pub enum CompletionShell {
    Bash,
    #[value(name = "powershell")]
    PowerShell,
}

const REPOS_COLUMNS: &str = "\
Columns:
  ALL OPEN      Wave's own count of the repository's open issues, including
                assigned ones and ones that already have a PR
  AVAILABLE     Open issues with no assignee and no PR, counted from the cached
                issue scope (`dwave sync --unassigned --no-pr`); `-` until it
                is synced
  WEIGHTED PTS  Points of those available issues times the repository multiplier
  POINTS LEFT   The repository's remaining points budget; it only limits
                maintainers adding new issues, and issues already listed still
                pay in full
  MULT          The repository's points multiplier

JSON keeps each Wave record and adds `dwave_available` ({issues, points,
weighted_points, as_of}, or null while that scope is not synced).

FARM under a row marks a possible templated issue farm: at least 10 available
issues, and one author filed 80% or more of them or 50% or more share one title
template. JSON adds `dwave_authorship` ({issues, top_author, top_author_issues,
top_author_share, authors, similar_titles, similar_share, sample_title, farm},
or null while that scope is not synced); --hide-farms leaves farms out.

With --health or --sort merge-speed (GitHub, last 30 days; needs a token):
  MERGED 30D    PRs merged in the window (`60+`: the 60-PR sample is full)
  MEDIAN, P75   Hours from PR creation to merge (median, 75th percentile)
  AUTHORS       Distinct merged-PR authors other than the owner and bots
  CLOSED        Share of decided PRs closed without merge
  OPEN PRS      Open pull requests now
  LAST MERGE    Days since the latest merge
  HEALTHY       yes when median <= 12h (48h for Rust/Go), >= 8 authors, a
                merge within 10 days, and not archived

JSON adds `dwave_health` per record ({as_of, window_days, merged_prs,
merged_prs_capped, median_merge_hours, p75_merge_hours, outside_authors,
closed_unmerged_prs, closed_unmerged_capped, closed_unmerged_share, open_prs,
last_merged_at, primary_language, archived, owner, healthy}, or null when
unknown) and `meta.health_check`.";

const APPLIED_HELP: &str = "\
Drips posts a comment from your GitHub account (\"... has applied to work on
this issue\") when you apply, so GitHub search finds every application
(1 request per 100), and reading each issue's comments dates it (1 GraphQL
request per 100 issues with a token, 1 REST request per issue without).

Status: assigned (assigned to you on GitHub or Wave), pending (open and not
assigned to you, including issues GitHub shows assigned to someone else),
closed. Pending is a status count. SLOT and REASON estimate which waiting
applications and unreleased assignments use the 15 slots. A question mark
means unknown. Only a complete active --wave can show estimated remaining
slots. Check the Drips dashboard for withdrawals, rejections and actual usage.
Only --wave checks the cumulative 4 assignments per organization.

WAVE READ (UTC) dates each issue. SOURCE distinguishes cached and fetched
records. cached/budget or cached/error means --fresh kept an older record.

POINTS is the base score. MULT and WEIGHTED show the multiplier and the
estimated score. EARNED shows only known awards for this login, including
zero. With --wave, awards explicitly resolved in another wave are excluded.
Assigned work and pending applications have separate base/weighted totals.";

#[derive(Args)]
pub struct AppliedArgs {
    /// Compare reliable observations with the last check for this account and wave.
    /// Save confirmed applications even when individual assignments conflict.
    /// Initial conflicts are added silently once resolved. Exit 10 for changes.
    #[arg(long, requires = "wave")]
    pub changes: bool,

    /// Also track linked pull requests for applied issues. Requires --changes.
    #[arg(long, requires = "changes")]
    pub github: bool,

    /// Group a wave's applications by confirmed award, completion, open work or ambiguity.
    #[arg(long, requires = "wave", conflicts_with = "changes")]
    pub reconcile: bool,

    /// Show application counts and points by repository, organization and wave.
    #[arg(long, requires = "wave", conflicts_with_all = ["changes", "reconcile"])]
    pub summary: bool,

    /// Show visible applicants and GitHub assignment events during the wave.
    /// Uncached issue histories require a GitHub token.
    #[arg(long, requires = "wave", conflicts_with_all = ["changes", "reconcile", "summary"])]
    pub timeline: bool,

    /// GitHub login to look for [default: the login of the GitHub token].
    /// Without a token the search runs unauthenticated (10 searches/minute).
    #[arg(long, value_name = "LOGIN")]
    pub user: Option<String>,

    /// Count only applications made since then: a duration (7d), a date
    /// (2026-12-01, UTC midnight), or an RFC 3339 time.
    #[arg(long, value_name = "DURATION|DATE", conflicts_with = "wave")]
    pub since: Option<String>,

    /// Count only applications made during wave N, or the active wave
    /// (`current`), from the program's wave schedule.
    #[arg(long, value_name = "N|current", value_parser = wave_arg)]
    pub wave: Option<WaveSelector>,
}

/// A wave chosen by number or as the one active now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveSelector {
    Current,
    Number(u32),
}

fn wave_arg(raw: &str) -> Result<WaveSelector, String> {
    if raw.eq_ignore_ascii_case("current") {
        return Ok(WaveSelector::Current);
    }
    raw.parse::<u32>()
        .ok()
        .filter(|number| *number > 0)
        .map(WaveSelector::Number)
        .ok_or_else(|| format!("invalid wave {raw:?}; use a positive wave number or current"))
}

#[derive(Subcommand)]
pub enum ProgramCommand {
    /// Show a program and its details.
    Show {
        /// Program slug.
        slug: Option<String>,
    },
    /// Set the default Wave program.
    Use { slug: String },
}

#[derive(Args)]
pub struct WavesArgs {
    /// Show only waves active now.
    #[arg(long, conflicts_with_all = ["next", "number"])]
    pub current: bool,

    /// Show waves sharing the earliest scheduled start strictly after now.
    #[arg(long, conflicts_with = "number")]
    pub next: bool,

    /// Show a specific wave by number, regardless of status.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub number: Option<u32>,
}

#[derive(Args)]
pub struct IssuesArgs {
    /// Explain task categories using only the labels, title and description already returned.
    #[arg(long, conflicts_with_all = ["group_by", "explain"])]
    pub classify: bool,

    /// Start from a named filter. Explicit flags override its fields.
    #[arg(long, value_name = "NAME")]
    pub preset: Option<String>,

    #[command(flatten)]
    pub filter: FilterArgs,

    /// Sort descending by updated time (default), creation time, points, or
    /// weighted points (points × multiplier, rounded per issue). Ties use
    /// timestamps, repository and issue number. With --group-by, sort by
    /// totals or the group's newest issue. Groups default to issue count.
    #[arg(long, value_enum)]
    pub sort: Option<SortArg>,

    /// Number of issues per page [default: 20]. With --group-by, the number
    /// of groups per page [default: all].
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub limit: Option<u32>,

    /// One-based result page.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub page: u32,

    /// Count matches per group over the whole matching set (synced like
    /// `dwave sync`), one row per group, ordered by issue count, weighted
    /// points, then name unless --sort is given. With --github, requires
    /// an availability filter or --max-applicants and counts confirmed matches.
    #[arg(
        long,
        value_enum,
        value_name = "KEY",
        conflicts_with = "new_since_last"
    )]
    pub group_by: Option<GroupByArg>,

    /// Return every matching issue (synced like `dwave sync`); pair with --ndjson.
    #[arg(
        long,
        conflicts_with_all = ["limit", "page", "group_by", "new_since_last"]
    )]
    pub all: bool,

    /// Show only matches discovered since this query's last completed run.
    #[arg(long)]
    pub new_since_last: bool,

    /// Check issues against GitHub: one request per 100 issues with a token
    /// (GITHUB_TOKEN, GH_TOKEN, or `gh auth login`), cached for github_ttl.
    ///
    /// With a filter that asks for open issues nobody has taken (--no-pr,
    /// --unassigned, or a preset with either, without --has-pr, --assigned,
    /// or another --state), GitHub decides: the whole matching set is read
    /// (synced like `dwave sync`) and only issues GitHub shows as open,
    /// unassigned, and without an open pull request are listed. An open pull
    /// request counts when it closes the issue or is in the same repository
    /// and mentions it. Issues GitHub could not check are left out and the
    /// result is partial. With --new-since-last they remain queued for retry.
    /// Definitively missing issues are dropped without making the result
    /// partial. Without availability or --max-applicants filters, every
    /// row stays and gets its GitHub status.
    /// Without a token a check typically takes 2 requests per issue.
    #[arg(long)]
    pub github: bool,

    /// Require at most N distinct visible GitHub applicants, including zero.
    /// Missing or truncated history cannot establish an upper bound.
    #[arg(long, requires = "github", value_name = "N")]
    pub max_applicants: Option<u64>,

    /// Count visible GitHub application comments within wave N or the
    /// current wave, from its start up to (excluding) its end. Applies to
    /// --max-applicants too. By default all visible history counts.
    /// This does not indicate pending status or limit issue creation dates.
    #[arg(long, requires = "github", value_name = "N|current", value_parser = wave_arg)]
    pub applicants_wave: Option<WaveSelector>,

    /// Start a full scoped sync instead of an incremental refresh.
    #[arg(long, conflicts_with = "offline")]
    pub full: bool,

    /// Show the plan and its request cost instead of running it.
    ///
    /// A scoped sync of unknown size is measured with one probe request, plus
    /// the program record and --repo lookup when those are not cached. The
    /// next run reuses them. With --offline, --explain makes no requests.
    /// With --github it also states the GitHub requests, without making any.
    #[arg(long)]
    pub explain: bool,
}

impl IssuesArgs {
    pub const DEFAULT_LIMIT: u32 = 20;

    /// The issue sort, defaulting to updated time.
    pub fn sort(&self) -> Sort {
        self.sort.map_or(Sort::Updated, Sort::from)
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum GroupByArg {
    /// One row per repository (`repo.gitHubRepoFullName`).
    Repo,
}

#[derive(Args)]
pub struct ReposArgs {
    /// Inspect assignment events for one repository during a wave. Online reads need a GitHub token.
    #[arg(long, group = "repository_report", requires_all = ["repo", "wave"], conflicts_with_all = [
        "search", "languages", "sort", "limit", "page", "hide_farms", "health", "candidates", "candidates_by"
    ])]
    pub activity: bool,

    /// Group issues by applications, assignment, review and completion for one wave.
    /// Online GitHub history requires a token. The deadline window is the last 24 hours.
    #[arg(long, group = "repository_report", requires_all = ["repo", "wave"], conflicts_with_all = [
        "search", "languages", "sort", "limit", "page", "hide_farms", "health", "candidates", "candidates_by"
    ])]
    pub triage: bool,

    /// Exact repository for --activity or --triage.
    #[arg(long, requires = "repository_report", value_name = "OWNER/REPO")]
    pub repo: Option<String>,

    /// Wave window for --activity or --triage.
    #[arg(long, requires = "repository_report", value_name = "N|current", value_parser = wave_arg)]
    pub wave: Option<WaveSelector>,

    /// Fuzzy-match repository names and descriptions (for example, owner/repo).
    /// Without --sort, exact and closest name matches are listed first, ranked
    /// locally over every match.
    #[arg(long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Limit to a primary language. Repeat to match any supplied language.
    #[arg(long = "language", value_name = "LANG")]
    pub languages: Vec<String>,

    /// Sort every matching repository, descending, before paging: issues
    /// (Wave's open-issue count), stars, forks, available (open issues with no
    /// assignee and no PR), or weighted (their points times the multiplier).
    /// available and weighted sync open, unassigned issues with no PR.
    /// A complete catalogue with one identified repository narrows that
    /// sync to it. An empty catalogue skips it. Other sorts use cached counts.
    /// Defaults to issues; with --search the default is best name match first.
    /// merge-speed is ascending (fastest median merge first, unknown last) and
    /// ranks only the top --candidates (default 30) of the --candidates-by
    /// order, fetching their GitHub health (1 request per 20 uncached).
    #[arg(long, value_enum)]
    pub sort: Option<RepoSortArg>,

    /// Number of repositories per page, up to 100.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub limit: u32,

    /// One-based result page.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub page: u32,

    /// Leave out repositories marked FARM (templated issue farms), judged from
    /// the cached available-issue scope; needs that scope synced.
    #[arg(long)]
    pub hide_farms: bool,

    /// Add GitHub merge health for the repositories on this page: merged PRs,
    /// median and p75 hours to merge, outside authors, closed-unmerged share,
    /// open PRs, and last merge over the last 30 days. Needs a GitHub token;
    /// one GraphQL request per 20 uncached repositories (so at most 5 for a
    /// page of 100), cached per repository for health_ttl (12h).
    #[arg(long)]
    pub health: bool,

    /// With --sort merge-speed: how many repositories to rank, taken from the
    /// top of the --candidates-by order (1-100). Each 20 uncached candidates
    /// cost one GitHub request.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=100))]
    pub candidates: Option<u32>,

    /// With --sort merge-speed: the order the candidates are taken in
    /// [default: issues, or name match with --search].
    #[arg(long, value_name = "SORT", value_parser = candidates_by_parser())]
    pub candidates_by: Option<RepoSortArg>,
}

impl ReposArgs {
    pub const DEFAULT_CANDIDATES: u32 = 30;

    /// Whether the listing needs repository health.
    pub fn wants_health(&self) -> bool {
        self.health || matches!(self.sort, Some(RepoSortArg::MergeSpeed))
    }
}

/// `--candidates-by`: every repository sort except merge-speed, which
/// candidates are ranked by and cannot be taken in.
fn candidates_by_parser() -> impl clap::builder::TypedValueParser<Value = RepoSortArg> {
    use clap::builder::{PossibleValuesParser, TypedValueParser};
    PossibleValuesParser::new(
        RepoSortArg::value_variants()
            .iter()
            .filter(|sort| !matches!(sort, RepoSortArg::MergeSpeed))
            .filter_map(ValueEnum::to_possible_value),
    )
    .map(|name| RepoSortArg::from_str(&name, false).expect("a listed repository sort"))
}

#[derive(Clone, Copy, ValueEnum)]
pub enum RepoSortArg {
    Issues,
    Stars,
    Forks,
    Available,
    Weighted,
    /// Median hours to merge, fastest first, over the --candidates top
    /// repositories only (implies --health).
    MergeSpeed,
}

impl From<RepoSortArg> for RepoOrder {
    fn from(sort: RepoSortArg) -> Self {
        match sort {
            RepoSortArg::Issues => Self::Issues,
            RepoSortArg::Stars => Self::Stars,
            RepoSortArg::Forks => Self::Forks,
            RepoSortArg::Available => Self::Available,
            RepoSortArg::Weighted => Self::Weighted,
            // Ranked after the health lookup; candidates come in issue order.
            RepoSortArg::MergeSpeed => Self::Issues,
        }
    }
}

#[derive(Args)]
pub struct SyncArgs {
    /// Select a named filter. Explicit flags override its fields.
    #[arg(long, value_name = "PRESET")]
    pub scope: Option<String>,

    #[command(flatten)]
    pub filter: FilterArgs,

    /// Start a full sync instead of an incremental refresh.
    #[arg(long, conflicts_with = "offline")]
    pub full: bool,

    /// Show the plan and its request cost instead of running it.
    ///
    /// A scoped sync of unknown size is measured with one probe request, plus
    /// the program record and --repo lookup when those are not cached. The
    /// next run reuses them. With --offline, --explain makes no requests.
    #[arg(long)]
    pub explain: bool,
}

#[derive(Subcommand)]
pub enum RepoCommand {
    /// Inspect up to 16 manifests and configuration files on the default branch.
    /// Uses GitHub REST and the local cache. No checkout or project scripts.
    Inspect {
        #[arg(value_name = "OWNER/REPO")]
        repo: String,
        /// Check required tools locally. Results are never uploaded or cached.
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand)]
pub enum IssueCommand {
    /// Show issue details, verified links and any closure or Wave completion.
    Show {
        /// Wave UUID, OWNER/REPO#N, or GitHub issue URL.
        reference: String,

        /// Explain task categories from the issue's labels, title and available description.
        #[arg(long)]
        classify: bool,

        /// Include the issue description in human output. JSON already contains the Wave record.
        #[arg(long)]
        body: bool,

        /// Show the issue's GitHub state, assignees, and linked pull
        /// requests, and whether it is still available.
        #[arg(long)]
        github: bool,
    },
    /// Capture visible applicants and linked pull requests for one issue and wave.
    Snapshot {
        /// Wave UUID, OWNER/REPO#N, or GitHub issue URL.
        reference: String,

        /// Application window by wave number or the active wave.
        #[arg(long, value_name = "N|current", value_parser = wave_arg)]
        wave: WaveSelector,

        /// GitHub login to look for [default: the login of the GitHub token].
        #[arg(long, value_name = "LOGIN")]
        user: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum WatchCommand {
    /// Add one or more issues to the watchlist.
    Add {
        /// Wave UUIDs, OWNER/REPO#N references, or GitHub issue URLs.
        #[arg(required = true, value_name = "REF")]
        refs: Vec<String>,

        /// Attach a note to the watch entries.
        #[arg(long)]
        note: Option<String>,
    },
    /// Remove one or more issues from the watchlist.
    Rm {
        /// Wave UUIDs, OWNER/REPO#N references, or GitHub issue URLs.
        #[arg(required = true, value_name = "REF")]
        refs: Vec<String>,
    },
    /// List watched issues.
    List {
        /// Mark each issue you applied to, from GitHub search and the
        /// issue's comments (needs a GitHub token).
        #[arg(long)]
        applied: bool,
    },
    /// Refresh and compare watched issues. Exit 10 when changes are found.
    Check {
        /// Cross-check watched issues with GitHub, 100 issues per request.
        #[arg(long)]
        github: bool,
    },
    /// Show the snapshot history for one or all watched issues.
    Log {
        /// Wave UUID, OWNER/REPO#N, or GitHub issue URL.
        reference: Option<String>,

        /// Age of the oldest snapshot to show.
        #[arg(long, default_value = "7d", value_parser = duration_arg)]
        since: Duration,
    },
}

#[derive(Subcommand)]
pub enum AwardsCommand {
    /// Compare two reports saved with `applied --wave N --reconcile --json`.
    ///
    /// Shows awards recorded or corrected since the first report. Reads only
    /// the two files: no requests, credentials or cache. Both must be complete
    /// and cover the same account, program and wave.
    Diff {
        /// The older report.
        before: PathBuf,
        /// The newer report.
        after: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum PresetCommand {
    /// List available filter presets.
    List,
    /// Save a named filter.
    Save {
        name: String,
        #[command(flatten)]
        filter: FilterArgs,
    },
    /// Remove a custom preset or hide a built-in preset.
    Rm { name: String },
}

#[derive(Subcommand)]
pub enum CacheCommand {
    /// Check the SQLite cache read-only, without creating or migrating it.
    Doctor,
    /// Recover into a new file and validate it. Never switch databases automatically.
    Rebuild {
        /// New destination path in an existing private directory.
        #[arg(long, value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
        to: PathBuf,
    },
    /// Show counts for the local cache.
    Stats,
    /// Prune cached data older than a cutoff.
    Prune {
        #[arg(long, default_value = "30d", value_parser = duration_arg)]
        older_than: Duration,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Read a setting.
    Get { key: String },
    /// Write a setting.
    Set { key: String, value: String },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum SortArg {
    Points,
    Weighted,
    Updated,
    Created,
}

impl From<SortArg> for Sort {
    fn from(sort: SortArg) -> Self {
        match sort {
            SortArg::Points => Self::Points,
            SortArg::Weighted => Self::Weighted,
            SortArg::Updated => Self::Updated,
            SortArg::Created => Self::Created,
        }
    }
}

#[derive(Args)]
pub struct FilterArgs {
    /// Issue state; use all to match any state.
    #[arg(long, value_name = "STATE")]
    state: Option<String>,

    /// Pending applications: N, N..=M, ..=M, or N...
    #[arg(long, value_name = "COUNT_OR_RANGE", value_parser = pending_arg)]
    pending: Option<Bounds>,

    /// Match Wave records showing no application history. For visible
    /// GitHub comments use issues --github --max-applicants 0.
    #[arg(long, conflicts_with = "has_applications")]
    never_applied: bool,

    /// Match issues that have had at least one application.
    #[arg(long)]
    has_applications: bool,

    /// Match assigned issues.
    #[arg(long, conflicts_with = "unassigned")]
    assigned: bool,

    /// Match unassigned issues. Open candidates exclude completed Wave work.
    #[arg(long)]
    unassigned: bool,

    /// Match issues with a linked PR in Wave.
    #[arg(long, conflicts_with = "no_pr")]
    has_pr: bool,

    /// Match issues with no linked PR in Wave. Open candidates exclude completed Wave work.
    #[arg(long)]
    no_pr: bool,

    /// Minimum issue points, inclusive.
    #[arg(long)]
    min_points: Option<u32>,

    /// Maximum issue points, inclusive.
    #[arg(long)]
    max_points: Option<u32>,

    /// Limit to repositories. Repeat to match any supplied repository.
    #[arg(long = "repo", value_name = "OWNER/REPO")]
    repos: Vec<String>,

    /// Require this label. Repeat to require additional labels.
    #[arg(long = "label", value_name = "NAME")]
    labels: Vec<String>,

    /// Match a case-insensitive substring in the issue title.
    #[arg(long)]
    search: Option<String>,

    /// Match issues updated within this duration (for example, 7d).
    #[arg(long, value_parser = duration_arg)]
    updated_since: Option<Duration>,

    /// Leave out issues you applied to, found with GitHub search (cached
    /// for github_ttl) and confirmed on the listed issues by reading their
    /// comments. Needs a GitHub token. Ignored by `sync`.
    #[arg(long)]
    exclude_applied: bool,
}

impl FilterArgs {
    pub fn apply(&self, mut filter: Filter) -> anyhow::Result<Filter> {
        if let Some(state) = &self.state {
            let state = state.to_ascii_lowercase();
            filter.state = (state != "all").then_some(state);
        }
        if let Some(bounds) = self.pending {
            filter.pending = Some(bounds);
        }
        if let Some(value) = switch_pair(self.never_applied, self.has_applications) {
            filter.never_applied = Some(value);
        }
        if let Some(value) = switch_pair(self.assigned, self.unassigned) {
            filter.assigned = Some(value);
        }
        if let Some(value) = switch_pair(self.has_pr, self.no_pr) {
            filter.has_pr = Some(value);
        }
        if self.min_points.is_some() || self.max_points.is_some() {
            let points = filter.points.get_or_insert(Bounds {
                min: None,
                max: None,
            });
            points.min = self.min_points.or(points.min);
            points.max = self.max_points.or(points.max);
        }
        if !self.repos.is_empty() {
            filter.repos.clone_from(&self.repos);
        }
        if !self.labels.is_empty() {
            filter.labels.clone_from(&self.labels);
        }
        if let Some(search) = &self.search {
            filter.search = Some(search.clone());
        }
        if let Some(duration) = self.updated_since {
            filter.updated_since = Some(duration.as_secs());
        }
        if self.exclude_applied {
            filter.exclude_applied = true;
        }
        validate_filter(&filter)?;
        Ok(filter)
    }
}

fn switch_pair(positive: bool, negative: bool) -> Option<bool> {
    (positive || negative).then_some(positive)
}

fn pending_arg(raw: &str) -> Result<Bounds, String> {
    let error =
        || format!("invalid pending applications range {raw:?}; use N, N..=M, ..=M, or N..");
    let number = |part: &str| part.parse::<u32>().map_err(|_| error());
    if let Some((min, max)) = raw.split_once("..=") {
        let min = (!min.is_empty()).then(|| number(min)).transpose()?;
        let max = number(max)?;
        if min.is_some_and(|min| min > max) {
            return Err(error());
        }
        return Ok(Bounds {
            min,
            max: Some(max),
        });
    }
    if let Some(min) = raw.strip_suffix("..") {
        return Ok(Bounds {
            min: Some(number(min)?),
            max: None,
        });
    }
    let value = number(raw)?;
    Ok(Bounds {
        min: Some(value),
        max: Some(value),
    })
}

fn duration_arg(raw: &str) -> Result<Duration, String> {
    parse_duration(raw).map_err(|error| error.to_string())
}
