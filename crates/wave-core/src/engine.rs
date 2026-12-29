use crate::filter::{
    github_issue_number, has_pr, issue_time, repo_name, Bound, EstimateBasis, Filter, Measured,
    Mode, NextRun, NextSync, Plan, Sort, WAVE_HAS_PR_FIELD,
};
use crate::repos::{self, available_filter, Availability, RepoOrder};
use crate::source::{
    BudgetExhausted, Page, RemoteQuery, RepoQuery, RepoSort, WaveSource, PAGE_LIMIT,
};
use crate::store::{record_id, Cached, DiscoveryPage, Scan, ScanKind, ScopeState, Store};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

const SCOPE_LOCK_WAIT: Duration = Duration::from_millis(500);
/// Wave's repository search is fuzzy and loosely ranked, so an exact
/// `owner/repo` is not always on the first page.
const REPO_LOOKUP_PAGES: u32 = 5;
/// One repository-search request plus the listing's probe and first page.
const REPO_LOOKUP_MIN_BUDGET: u64 = 3;
/// The most requests a `--repo` lookup sends, plus the probe and one page of
/// the repository's own listing.
const REPO_LOOKUP_MAX_BUDGET: u64 =
    REPO_LOOKUP_PAGES as u64 + REPO_ISSUE_SEARCH_PAGES as u64 + 1 + 2;
/// One repository-search request plus one page of the repository's issues.
const GITHUB_LOOKUP_MIN_BUDGET: u64 = 2;
/// Pages of a Wave issue search by repository name read to find one of the
/// repository's issues when the repository search misses it.
const REPO_ISSUE_SEARCH_PAGES: u32 = 2;
/// The most a run may raise its own budget to for a first full sync, when
/// the caller set no explicit cap (see [`EngineConfig::auto_max_requests`]).
pub const AUTO_MAX_REQUESTS: u64 = 400;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Freshness {
    Offline,
    #[default]
    Default,
    Fresh,
}

impl Freshness {
    pub fn allows_fetch(
        self,
        as_of: Option<DateTime<Utc>>,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> bool {
        match self {
            Self::Offline => false,
            Self::Default => is_stale(as_of, ttl, now),
            Self::Fresh => true,
        }
    }
}

fn is_stale(as_of: Option<DateTime<Utc>>, ttl: Duration, now: DateTime<Utc>) -> bool {
    as_of.is_none_or(|as_of| {
        now.signed_duration_since(as_of)
            .to_std()
            .is_ok_and(|age| age >= ttl)
    })
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub program_ttl: Duration,
    pub waves_ttl: Duration,
    pub listing_ttl: Duration,
    pub issue_ttl: Duration,
    pub overlap: Duration,
    pub full_interval: Duration,
    pub max_requests: u64,
    /// When set, a first full sync that does not fit `max_requests` raises
    /// the run's budget to the measured size plus spare for retries, up to
    /// this ceiling, instead of failing. `None` keeps `max_requests` strict.
    pub auto_max_requests: Option<u64>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            program_ttl: Duration::from_secs(7 * 24 * 60 * 60),
            waves_ttl: Duration::from_secs(6 * 60 * 60),
            listing_ttl: Duration::from_secs(10 * 60),
            issue_ttl: Duration::from_secs(5 * 60),
            overlap: Duration::from_secs(10 * 60),
            full_interval: Duration::from_secs(24 * 60 * 60),
            max_requests: 50,
            auto_max_requests: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ListingOptions {
    pub freshness: Freshness,
    pub sort: Sort,
    pub limit: u32,
    pub page: u32,
    pub new_since_last: bool,
    /// With `new_since_last`: hand the new issues out without counting them
    /// as delivered. The caller settles each one it is done with through
    /// [`Engine::acknowledge_new`]; the next report hands the rest out
    /// again, as it does when the caller never gets that far.
    pub hold_new: bool,
    pub full: bool,
    pub sync: bool,
    /// Return every match of the scoped sync instead of one page; `limit`
    /// and `page` are ignored.
    pub all: bool,
}

impl Default for ListingOptions {
    fn default() -> Self {
        Self {
            freshness: Freshness::Default,
            sort: Sort::Updated,
            limit: 20,
            page: 1,
            new_since_last: false,
            hold_new: false,
            full: false,
            sync: false,
            all: false,
        }
    }
}

impl ListingOptions {
    fn validate(self) -> Result<()> {
        if self.page == 0 || self.limit == 0 {
            bail!("page and limit must be positive");
        }
        if self.full && self.freshness == Freshness::Offline {
            bail!("a full sync requires network access");
        }
        if self.all && self.new_since_last {
            bail!("a whole-set listing cannot report only new matches");
        }
        Ok(())
    }

    fn target(self, filter: &Filter) -> u64 {
        // Local title and completion checks can remove rows from Wave's
        // total. Confirm a match beyond the page before advertising it.
        u64::from(self.page) * u64::from(self.limit)
            + u64::from(filter.search.is_some() || filter.asks_for_availability())
    }

    fn passthrough_limit(self, filter: &Filter, found: u64, continuing: bool) -> u32 {
        // Keep the first candidate page small. Once a cursor is needed,
        // a run of completed issues could otherwise cost one request per row.
        if filter.search.is_some() || (continuing && filter.asks_for_availability()) {
            PAGE_LIMIT
        } else {
            (self.target(filter) - found).min(u64::from(PAGE_LIMIT)) as u32
        }
    }

    fn describe_passthrough(self, filter: &Filter, plan: &mut Plan) {
        plan.remote.limit = self.passthrough_limit(filter, 0, false);
        plan.estimated_requests = filter
            .search
            .is_none()
            .then(|| self.target(filter).div_ceil(u64::from(PAGE_LIMIT)));
    }

    fn offset(self) -> usize {
        usize::try_from(u64::from(self.page - 1) * u64::from(self.limit)).unwrap_or(usize::MAX)
    }

    fn forced_scope(self) -> bool {
        self.full || self.sync || self.new_since_last || self.all
    }
}

/// A first full sync that does not fit the request budget; the message
/// says what budget does.
#[derive(Debug)]
struct ScopeOverBudget(String);

impl std::fmt::Display for ScopeOverBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}, or narrow with --repo OWNER/REPO", self.0)
    }
}

impl std::error::Error for ScopeOverBudget {}

#[derive(Debug)]
pub struct Refresh<T> {
    pub data: T,
    pub as_of: Option<DateTime<Utc>>,
    pub partial: bool,
    pub warnings: Vec<String>,
}

impl<T> Refresh<T> {
    fn fetched(data: T, as_of: DateTime<Utc>) -> Self {
        Self {
            data,
            as_of: Some(as_of),
            partial: false,
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub struct Listing {
    pub data: Vec<Value>,
    pub as_of: Option<DateTime<Utc>>,
    pub partial: bool,
    pub warnings: Vec<String>,
    pub total: u64,
    /// False when the rows served miss part of the scope, or a title search
    /// has only counted matches in a prefix. A failed program refresh alone
    /// leaves it true; `partial` reports that.
    pub total_exact: bool,
    pub plan: Plan,
    /// Original selection for [`Engine::acknowledge_new`] when
    /// [`ListingOptions::hold_new`] was requested.
    pub held: Option<DiscoveryPage>,
}

/// One page of Wave program-repository records, kept verbatim.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoPage {
    pub data: Vec<Value>,
    pub total: Option<u64>,
    /// Wave reported another page; the only continuation signal when it
    /// omits the total.
    #[serde(default)]
    pub has_next: bool,
}

/// What [`Engine::ranked_repos`] lists: one locally sorted page of every repository
/// matching `search` and `languages`.
#[derive(Debug, Clone)]
pub struct RepoOptions {
    pub freshness: Freshness,
    /// Wave's fuzzy match over repository names and descriptions.
    pub search: Option<String>,
    /// Primary languages; Wave matches any of them.
    pub languages: Vec<String>,
    /// `None` ranks a search's matches by how closely their names match it
    /// and sorts by [`RepoOrder::Issues`] otherwise.
    pub sort: Option<RepoOrder>,
    pub limit: u32,
    /// One-based page of the sorted catalogue.
    pub page: u32,
    /// Leave out repositories that [`crate::farm::AUTHORSHIP_FIELD`] marks
    /// as templated issue farms; needs the cached available-issue scope.
    pub hide_farms: bool,
}

fn repo_search(search: Option<&str>) -> Option<&str> {
    search.map(str::trim).filter(|search| !search.is_empty())
}

fn repo_languages(languages: &[String]) -> Vec<String> {
    let mut languages: Vec<_> = languages
        .iter()
        .map(|language| language.trim().to_lowercase())
        .filter(|language| !language.is_empty())
        .collect();
    languages.sort_unstable();
    languages.dedup();
    languages
}

impl RepoOptions {
    /// The search text Wave receives, if any.
    fn search(&self) -> Option<&str> {
        repo_search(self.search.as_deref())
    }

    /// The local sort key; `None` ranks a search by name match.
    fn order(&self) -> Option<RepoOrder> {
        self.sort
            .or_else(|| self.search().is_none().then_some(RepoOrder::Issues))
    }
}

impl Default for RepoOptions {
    fn default() -> Self {
        Self {
            freshness: Freshness::Default,
            search: None,
            languages: Vec::new(),
            sort: None,
            limit: 20,
            page: 1,
            hide_farms: false,
        }
    }
}

#[derive(Debug)]
pub struct RepoListing {
    /// Wave program-repository records, verbatim apart from the added
    /// [`repos::AVAILABLE_FIELD`].
    pub data: Vec<Value>,
    pub as_of: Option<DateTime<Utc>>,
    pub partial: bool,
    pub warnings: Vec<String>,
    /// Repositories that were sorted, across every page.
    pub total: u64,
    /// False unless the catalogue is complete, so `total` counts every
    /// matching repository.
    pub total_exact: bool,
}

/// Upstream repository pages in a row without a new repository, while Wave
/// reports no count and still advertises another page, after which a fetch
/// stops as unfinished.
const REPO_IDLE_PAGES: u32 = 3;

/// A program's repositories for one search and language set, in fetch order.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RepoCatalogue {
    data: Vec<Value>,
    /// Wave's own count of matching repositories.
    total: Option<u64>,
    /// Upstream pages fetched so far; an unfinished fetch resumes after them.
    pages: u32,
    /// Whether this is the progress of a fetch that has not finished.
    #[serde(skip)]
    unfinished: bool,
    /// The refresh that produced these rows, allocated in order by the
    /// store; rows from earlier builds have 0. A later refresh supersedes an
    /// earlier one, whatever their timestamps say.
    #[serde(default)]
    generation: u64,
}

/// Match the readers of the shared repo_listings table during recovery.
/// Older pages lack has_next and older catalogues lack generation.
pub(crate) fn valid_repo_listing(key: &str, text: &str) -> bool {
    if let Ok((kind, _, _, _)) =
        serde_json::from_str::<(String, String, Option<String>, Vec<String>)>(key)
    {
        match kind.as_str() {
            "catalogue" | "unfinished-catalogue" => {
                return serde_json::from_str::<RepoCatalogue>(text).is_ok_and(|row| {
                    row.generation < i64::MAX as u64
                        && (kind == "catalogue" || row.pages < u32::MAX)
                });
            }
            "catalogue-generation" => {
                // next_repo_generation increments a signed SQLite integer.
                return serde_json::from_str::<u64>(text).is_ok_and(|n| n < i64::MAX as u64);
            }
            _ => {}
        }
    } else if serde_json::from_str::<(String, RepoQuery)>(key).is_ok() {
        return serde_json::from_str::<RepoPage>(text).is_ok();
    }
    let Ok(body) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    if key.starts_with("wave-absent-v2:") {
        body["repo"].is_string() && body["number"].is_u64()
    } else if key.starts_with("repo-recheck-v1:") {
        body["repo"].is_string() && body["id"].is_string()
    } else {
        true
    }
}

/// Why a catalogue fetch ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogueEnd {
    /// Every matching repository is listed.
    Complete,
    Budget,
    /// Pages in a row added no repository while Wave advertised more.
    Idle,
    /// Wave's last page left the listing short of Wave's own count.
    Short,
}

/// How [`Engine::issues_by_github`] settled a GitHub issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaveLookup {
    /// From the cache, including a cached record kept after a failed refresh.
    Cached,
    /// Fetched from Wave in this run, and cached.
    Fetched,
    /// Wave has no such issue in the program: a complete listing of the
    /// repository's Wave issues (one that showed the repository's own
    /// issues under its UUID, as many as Wave counted) lacks it, or a
    /// complete listing of the whole program does. A repository search
    /// that misses the repository proves nothing.
    NotInWave,
    /// Not cached, and offline runs make no request.
    SkippedOffline,
    /// Not cached, and the request budget ran out first.
    SkippedBudget,
    /// The lookup failed; the warnings say why.
    Error,
}

/// The results of [`Engine::issues_by_github`].
#[derive(Debug, Clone, Default)]
pub struct GitHubLookup {
    /// One per reference, in order, with the Wave record when known.
    pub results: Vec<(WaveLookup, Option<Value>)>,
    pub warnings: Vec<String>,
}

/// The Wave issue served for one GitHub reference.
#[derive(Debug, Clone)]
pub struct WaveIssueLookup {
    pub how: WaveLookup,
    pub issue: Option<Value>,
    /// When Wave served this issue, independent of GitHub's search and comments.
    pub fetched_at: Option<DateTime<Utc>>,
    /// Why a refresh kept an older record: `SkippedBudget`, `Error`, or
    /// `SkippedOffline` when a change check needs newer evidence.
    pub fallback: Option<WaveLookup>,
}

impl WaveIssueLookup {
    fn missing(how: WaveLookup) -> Self {
        Self {
            how,
            issue: None,
            fetched_at: None,
            fallback: None,
        }
    }

    fn record(how: WaveLookup, issue: Cached<Value>) -> Self {
        Self {
            how,
            issue: Some(issue.data),
            // Match the cache's precision so an offline replay reports the same time.
            fetched_at: DateTime::from_timestamp_millis(issue.fetched_at.timestamp_millis()),
            fallback: None,
        }
    }
}

/// The results of [`Engine::issues_by_github_detailed`], in reference order.
#[derive(Debug, Clone, Default)]
pub struct DetailedGitHubLookup {
    pub results: Vec<WaveIssueLookup>,
    pub warnings: Vec<String>,
}

/// What a search of the program's repositories found.
enum RepoSearch {
    /// The UUID is cached now.
    Found,
    /// The search read to its last page without the repository.
    Absent,
    /// The repository is listed without a UUID.
    NoUuid,
    /// Fewer requests are left than the caller needs.
    TooSmall,
    Budget,
    Failed(anyhow::Error),
    /// Not on the first [`REPO_LOOKUP_PAGES`] pages.
    Unfinished,
}

/// What Wave's issues taught about a repository the repository search missed.
enum RepoEvidence {
    /// The UUID is cached now.
    Found,
    /// Fewer requests are left than the lookup needs.
    Budget,
    /// Not found; says what was tried, and whether every probe answered
    /// (a failed request proves nothing).
    Unknown(String, bool),
}

/// What [`Engine::recheck_repo_id`] settled about a cached repository UUID.
#[derive(Default)]
struct Recheck {
    /// Wave names another UUID now, which is cached.
    changed: bool,
    /// The cached UUID is current: found again just now, or learned or
    /// confirmed within the listing TTL.
    confirmed: bool,
    /// Why it could not be confirmed; the result may be incomplete.
    warning: Option<String>,
    /// A recheck within the listing TTL could not confirm it either and is
    /// not repeated: the empty result stands as the best evidence.
    note: Option<String>,
}

/// How [`Engine::resolve_repo`] settled a single `--repo`.
#[derive(Default)]
struct RepoResolution {
    warnings: Vec<String>,
    /// The repository could be neither resolved nor proven absent, so a
    /// listing of it would only scan the whole program: it is skipped.
    unresolved: bool,
    /// Why the budget stopped the lookup and what to do about it: the error
    /// of a run that cannot afford the program-wide listing either, whose
    /// size says nothing about the repository.
    stopped: Option<String>,
}

impl RepoResolution {
    fn warn(warning: String) -> Self {
        Self {
            warnings: vec![warning],
            ..Self::default()
        }
    }
}

/// Whether the filter names exactly one repository.
fn single_repo(filter: &Filter) -> bool {
    filter.repos.first().is_some_and(|first| {
        filter
            .repos
            .iter()
            .all(|name| name.eq_ignore_ascii_case(first))
    })
}

/// The refusal of a `--repo` that a complete repository catalogue lacks.
fn not_in_program(repo: &str, slug: &str) -> String {
    let hint = repo.rsplit('/').next().unwrap_or(repo);
    format!(
        "repository {repo} is not in the Wave program {slug}; find repositories with: dwave repos --search {hint}"
    )
}

/// The warning for a `--repo` that could be neither resolved nor proven absent.
fn unresolved_repo(repo: &str, slug: &str, why: &str, tried: &str) -> String {
    format!(
        "could not resolve repository {repo} in the Wave program {slug}: {why}, and {tried}; it was not listed, since only its UUID narrows the listing to it. Record its UUID with `dwave issue show {repo}#N` (N: one of its issue numbers) or `dwave repos --program {slug}` (reads the whole repository catalogue), then rerun"
    )
}

/// The first page of a program's issues, as GitHub references read it.
enum ProgramPage {
    Unread,
    /// The page is all of the program's issues.
    Complete(Cached<Vec<Value>>),
    /// Why the page is not all of them (or could not be read), and the page.
    Partial(String, Cached<Vec<Value>>),
}

impl ProgramPage {
    fn find(&self, program_id: &str, repo: &str, number: u64) -> Option<Cached<Value>> {
        let page = match self {
            Self::Unread => return None,
            Self::Complete(page) | Self::Partial(_, page) => page,
        };
        let issue = page
            .data
            .iter()
            .find(|issue| matches_reference(issue, program_id, repo, number))?;
        Some(Cached {
            data: issue.clone(),
            fetched_at: page.fetched_at,
        })
    }
}

/// Repository UUIDs can go stale. Neither a UUID nor a fuzzy title match
/// identifies a GitHub issue without its full name, number and program.
fn lookup_identity<'a>(issue: &'a Value, program_id: &str) -> Option<(&'a str, u64)> {
    if issue["waveProgramId"].as_str()? != program_id || record_id(issue).is_err() {
        return None;
    }
    let repo = repo_name(issue)?;
    let (owner, name) = repo.split_once('/')?;
    if !valid_repo_part(owner) || !valid_repo_part(name) {
        return None;
    }
    Some((repo, github_issue_number(issue).filter(|n| *n > 0)?))
}

fn matches_reference(issue: &Value, program_id: &str, repo: &str, number: u64) -> bool {
    lookup_identity(issue, program_id)
        .is_some_and(|(name, n)| name.eq_ignore_ascii_case(repo) && n == number)
}

/// Prefer a distinctive code span, then a pair of adjacent words. Don't
/// repeat the original query or search for a bare issue number.
fn title_fragment(title: &str) -> Option<String> {
    let mut parts = title.split('`').skip(1);
    while let (Some(code), Some(_)) = (parts.next(), parts.next()) {
        let code = code.trim();
        if (4..=64).contains(&code.len()) && code.chars().any(char::is_alphabetic) {
            return Some(code.to_owned());
        }
    }
    let words: Vec<_> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let pair = words
        .windows(2)
        .filter(|pair| {
            pair.iter()
                .all(|word| word.len() >= 3 && word.chars().any(char::is_alphabetic))
        })
        .max_by_key(|pair| pair[0].len() + pair[1].len())?;
    let fragment = pair.join(" ");
    (fragment != title.trim()).then_some(fragment)
}

/// What paging a listing of Wave issues for one GitHub issue found.
enum PageLookup {
    /// Found, verified by repository and number, and cached.
    Found(Cached<Value>),
    /// The listing ended with as many issues as Wave counted, without it.
    Absent,
    /// A repository-scoped listing ended without any issue of the
    /// repository, as one under a stale repository UUID does; `complete`
    /// when it listed as many issues as Wave counted.
    NoRepoIssues { complete: bool },
    /// A request for a page was denied by the budget.
    Budget,
    /// The page limit or Wave's count left it unsettled.
    Unsettled,
}

/// What looking up one GitHub issue the way `dwave issue show OWNER/REPO#N`
/// does found.
enum ReferenceSearch {
    /// Found, verified by repository and number, and cached.
    Found(Cached<Value>),
    /// A complete listing of the program's Wave issues lacks it.
    Absent,
    Budget,
    /// Neither found nor proven absent; says what was tried.
    Unknown(String),
}

pub struct Engine<'a, S: WaveSource + ?Sized> {
    store: &'a mut Store,
    source: &'a S,
    config: EngineConfig,
    calls: u64,
    /// Repositories (program ID and lowercased name) whose cached UUID this
    /// run has already rechecked, so a recheck happens at most once.
    rechecked_repos: HashSet<String>,
}

impl<'a, S: WaveSource + ?Sized> Engine<'a, S> {
    pub fn new(store: &'a mut Store, source: &'a S, config: EngineConfig) -> Self {
        Self {
            store,
            source,
            config,
            calls: 0,
            rechecked_repos: HashSet::new(),
        }
    }

    pub fn program(&mut self, slug: &str, freshness: Freshness) -> Result<Refresh<Value>> {
        let slug = slug.trim().to_ascii_lowercase();
        if slug.is_empty() {
            bail!("program slug is empty");
        }
        let cached = self.store.cached_program(&slug)?;
        let now = Utc::now();
        let ttl = self.config.program_ttl;
        let as_of = cached.as_ref().map(|value| value.fetched_at);
        if freshness.allows_fetch(as_of, ttl, now) {
            match self.request(|source| source.program(&slug)) {
                Some(result) => {
                    let data = result?;
                    record_id(&data).with_context(|| format!("Wave program {slug}"))?;
                    let now = Utc::now();
                    self.store.save_program(&slug, &data, now)?;
                    return Ok(Refresh::fetched(data, now));
                }
                None => return Ok(cached_value(cached, Value::Null, true, "program", ttl, now)),
            }
        }
        Ok(cached_value(
            cached,
            Value::Null,
            false,
            "program",
            ttl,
            now,
        ))
    }

    pub fn waves(&mut self, program_id: &str, freshness: Freshness) -> Result<Refresh<Vec<Value>>> {
        use crate::store::WaveSchedule;
        // Serialize schedule page checkpoints so one refresh cannot replace a
        // completed schedule with a prefix from another run.
        let guard = if freshness == Freshness::Offline {
            None
        } else {
            self.store
                .lock_scope(&format!("waves:{program_id}"), SCOPE_LOCK_WAIT)?
        };
        let cached = self.store.cached_waves(program_id)?;
        let now = Utc::now();
        let ttl = self.config.waves_ttl;
        let as_of = cached.as_ref().map(|row| row.fetched_at);
        let next = cached.as_ref().and_then(|row| row.data.next_page);
        let cached_result = |budget| {
            let rows = cached.clone().map(|row| Cached {
                data: row.data.data,
                fetched_at: row.fetched_at,
            });
            let mut result = cached_value(rows, Vec::new(), budget, "waves", ttl, now);
            if next.is_some() {
                result.partial = true;
                result.warnings.push(
                    "the cached Wave schedule is incomplete; rerun online to continue".into(),
                );
            }
            result
        };
        if freshness == Freshness::Offline
            || (next.is_none() && !freshness.allows_fetch(as_of, ttl, now))
        {
            return Ok(cached_result(false));
        }
        if guard.is_none() {
            let mut result = cached_result(false);
            result.partial = true;
            result
                .warnings
                .push("another process is refreshing the Wave schedule".into());
            return Ok(result);
        }
        let mut page = if freshness == Freshness::Fresh {
            1
        } else {
            next.unwrap_or(1)
        };
        let mut rows = if page == 1 {
            Vec::new()
        } else {
            cached.as_ref().unwrap().data.data.clone()
        };
        let mut seen: HashSet<String> = rows
            .iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect();
        // A resumed schedule is only as recent as its first page.
        let mut as_of = if page > 1 { as_of } else { None };
        let mut advanced = false;
        loop {
            let Some(result) =
                self.request(|source| source.waves_page(program_id, PAGE_LIMIT, page))
            else {
                if advanced {
                    return Ok(Refresh {
                        data: rows, as_of, partial: true,
                        warnings: vec!["request budget reached before finishing the Wave schedule; rerun to continue".into()],
                    });
                }
                return Ok(cached_result(true));
            };
            let fetched = result?;
            let before = rows.len();
            for row in fetched.data {
                if row["id"]
                    .as_str()
                    .is_none_or(|id| seen.insert(id.to_owned()))
                {
                    rows.push(row);
                }
            }
            let more = fetched.next_cursor.is_some();
            ensure!(
                !more || rows.len() > before,
                "Wave schedule page made no progress"
            );
            let short = !more
                && fetched
                    .total
                    .is_some_and(|total| (rows.len() as u64) < total);
            let next_page = if short {
                Some(1)
            } else if more {
                Some(page.checked_add(1).context("Wave schedule page overflow")?)
            } else {
                None
            };
            let at = *as_of.get_or_insert_with(Utc::now);
            let schedule = WaveSchedule {
                data: rows,
                next_page,
            };
            self.store.save_waves(program_id, &schedule, at)?;
            rows = schedule.data;
            if short {
                return Ok(Refresh {
                    data: rows, as_of, partial: true,
                    warnings: vec!["Wave's final schedule page fell short of its reported total; rerun online to refresh the schedule".into()],
                });
            }
            match next_page {
                Some(next) => {
                    page = next;
                    advanced = true;
                }
                None => return Ok(Refresh::fetched(rows, at)),
            }
        }
    }

    /// One page of a program's repositories, cached for the listing TTL.
    /// Every returned repository also teaches the store its UUID for `--repo`.
    /// For ordering across pages by program slug, see [`Self::ranked_repos`].
    pub fn repos(
        &mut self,
        program_id: &str,
        query: &RepoQuery,
        freshness: Freshness,
    ) -> Result<Refresh<RepoPage>> {
        ensure!(
            (1..=PAGE_LIMIT).contains(&query.limit) && query.page > 0,
            "repository listing needs a limit between 1 and {PAGE_LIMIT} and a positive page"
        );
        let query = RepoQuery {
            search: repo_search(query.search.as_deref()).map(str::to_owned),
            languages: repo_languages(&query.languages),
            ..query.clone()
        };
        let key = serde_json::to_string(&(program_id, &query))?;
        let cached: Option<Cached<RepoPage>> = self.store.cached_repo_listing(&key)?;
        let now = Utc::now();
        let ttl = self.config.listing_ttl;
        let as_of = cached.as_ref().map(|value| value.fetched_at);
        if freshness.allows_fetch(as_of, ttl, now) {
            match self.request(|source| source.program_repos(program_id, &query)) {
                Some(result) => {
                    let page = result?;
                    let mut data = page.data;
                    // Wave ignores sortBy=issueCount while searching; order the
                    // page locally so every sort key behaves the same way.
                    if let Some(sort) = query.sort {
                        data.sort_by_key(|record| std::cmp::Reverse(sort.value(record)));
                    }
                    let data = RepoPage {
                        data,
                        total: page.total,
                        has_next: page.next_cursor.is_some(),
                    };
                    let now = Utc::now();
                    self.store.save_repo_ids(program_id, &data.data, now)?;
                    self.store.save_repo_listing(&key, &data, now)?;
                    return Ok(Refresh::fetched(data, now));
                }
                None => {
                    return Ok(cached_value(
                        cached,
                        RepoPage::default(),
                        true,
                        "repository listing",
                        ttl,
                        now,
                    ))
                }
            }
        }
        Ok(cached_value(
            cached,
            RepoPage::default(),
            false,
            "repository listing",
            ttl,
            now,
        ))
    }

    /// One page of a program's repositories, sorted over the whole matching
    /// catalogue; a search without a sort key lists the closest name matches
    /// first. Each record gains [`repos::AVAILABLE_FIELD`] from the cached
    /// available-issue scope; only an availability sort key may sync that
    /// scope, so every other listing costs the catalogue requests alone.
    pub fn ranked_repos(
        &mut self,
        program_slug: &str,
        options: &RepoOptions,
    ) -> Result<RepoListing> {
        ensure!(
            (1..=PAGE_LIMIT).contains(&options.limit) && options.page > 0,
            "repository listing needs a limit between 1 and {PAGE_LIMIT} and a positive page"
        );
        let order = options.order();
        let ranked = order.is_some_and(RepoOrder::needs_availability);
        // Fetched at most once: the issue listing below reuses this record.
        let program = self.program(program_slug, options.freshness)?;
        let program_id = program.data["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Wave response is missing an ID")
            .context("program response missing its ID")?
            .to_owned();
        let catalogue = self.repo_catalogue(&program_id, options)?;
        let mut partial = program.partial || catalogue.partial;
        // Only the rows of a complete catalogue that Wave's count agrees with
        // count every matching repository, whether or not a refresh failed.
        let complete = catalogue.as_of.is_some() && !catalogue.data.unfinished;
        let mut total_exact = complete;
        let mut warnings = program.warnings;
        warnings.extend(catalogue.warnings);
        let mut data = catalogue.data.data;
        if let Some(total) = catalogue.data.total.filter(|_| complete) {
            let listed = data.len() as u64;
            if listed < total {
                partial = true;
                total_exact = false;
                warnings.push(format!(
                    "Wave counts {total} matching repositories but listed {listed}; its pages may have shifted during the fetch, so rerun with --fresh to list them again"
                ));
            }
        }

        if total_exact && data.is_empty() {
            // Wave's repository search is fuzzy and misses repositories that
            // are in the program, so its empty answer proves nothing.
            if let Some(search) = options.search() {
                total_exact = false;
                let slug = program_slug.trim().to_ascii_lowercase();
                let repo = if search
                    .split_once('/')
                    .is_some_and(|(owner, repo)| valid_repo_part(owner) && valid_repo_part(repo))
                {
                    search
                } else {
                    "OWNER/REPO"
                };
                warnings.push(format!(
                    "Wave's repository search listed nothing for \"{search}\", but it misses some repositories in the program; check one by name with: dwave issues --program {slug} --repo {repo}"
                ));
            }
            return Ok(RepoListing {
                data,
                as_of: catalogue.as_of,
                partial,
                warnings,
                total: 0,
                total_exact,
            });
        }

        // Only the complete catalogue, before pagination, can establish
        // that just one repository's issues are needed for this ranking.
        let only_repo = match data.as_slice() {
            [record] if total_exact => repo_name(record)
                .filter(|name| {
                    name.split_once('/').is_some_and(|(owner, repo)| {
                        valid_repo_part(owner) && valid_repo_part(repo)
                    })
                })
                .zip(record["repo"]["id"].as_str().filter(|id| !id.is_empty())),
            _ => None,
        };
        let scope = ListingOptions {
            freshness: if ranked {
                options.freshness
            } else {
                Freshness::Offline
            },
            all: true,
            ..ListingOptions::default()
        };
        // Its staleness and warnings are already this listing's own.
        let resolved = Refresh {
            data: program.data.clone(),
            as_of: program.as_of,
            partial: false,
            warnings: Vec::new(),
        };
        let mut filter = available_filter();
        let available = self
            .list_with_program(
                program_slug,
                resolved,
                &filter,
                scope,
                only_repo.map(|(_, id)| id),
            )
            // `repos` has no --repo flag to narrow the scope with.
            .map_err(|error| match error.downcast::<ScopeOverBudget>() {
                Ok(ScopeOverBudget(message)) => anyhow::anyhow!(message),
                Err(error) => error,
            })
            .with_context(|| {
                if ranked {
                    "could not sync the available issues that rank the repositories"
                } else {
                    "could not read the cached available issues"
                }
            })?;
        let slug = program_slug.trim().to_ascii_lowercase();
        let mut sync = format!("dwave sync --unassigned --no-pr --program {slug}");
        if let Some((name, _)) = only_repo {
            sync.push_str(&format!(" --repo {name}"));
            filter.repos.push(name.to_owned());
        }
        // An unfinished scope undercounts, so only a complete one is joined.
        let rollup = available
            .as_of
            .filter(|_| !available.partial)
            .map(|as_of| Availability::from_issues(&available.data, as_of));
        // A ranked online run has just synced the scope or found it fresh.
        let read_only = !ranked || options.freshness == Freshness::Offline;
        match &rollup {
            Some(_)
                if read_only && is_stale(available.as_of, self.config.listing_ttl, Utc::now()) =>
            {
                let as_of = available.as_of.map_or_else(String::new, |as_of| {
                    as_of.to_rfc3339_opts(SecondsFormat::Secs, true)
                });
                warnings.push(format!(
                    "available-issue counts are as of {as_of}; refresh them with: {sync}"
                ));
            }
            Some(_) => {}
            None if ranked => {
                partial = true;
                warnings.extend(
                    available
                        .warnings
                        .iter()
                        .map(|warning| format!("available issues: {warning}")),
                );
                warnings.push(format!(
                    "repositories are not ranked by available issues because that scope is not completely synced; rerun to continue, or run: {sync}"
                ));
            }
            None => {
                // What `--explain` forecasts for that sync's own run.
                let sync_options = ListingOptions {
                    sync: true,
                    limit: 1,
                    ..ListingOptions::default()
                };
                let next_run = self
                    .explain_within(
                        program_slug,
                        &filter,
                        sync_options,
                        self.config.max_requests,
                    )?
                    .next_run;
                let cost = match next_run.and_then(|run| run.requests.map(|n| (n, run.bound))) {
                    Some((requests, bound)) => {
                        let noun = if requests == 1 { "request" } else { "requests" };
                        match bound {
                            Bound::Exact => format!("{requests} {noun}"),
                            Bound::AtMost => format!("at most {requests} {noun}"),
                            Bound::AtLeast => format!("{requests} or more requests"),
                            Bound::About | Bound::Unknown => format!("about {requests} {noun}"),
                        }
                    }
                    None => "1 request per 100 available issues".to_owned(),
                };
                warnings.push(format!(
                    "available-issue counts are unknown until that scope is synced; run: {sync} ({cost})"
                ));
            }
        }
        Availability::annotate(rollup.as_ref(), &mut data);
        crate::farm::annotate(
            rollup.as_ref().map(|_| available.data.as_slice()),
            &mut data,
        );
        if options.hide_farms {
            if rollup.is_some() {
                data.retain(|record| !crate::farm::record_is_farm(record));
            } else {
                warnings.push(format!(
                    "issue farms are not hidden because the available-issue scope is not completely synced; run: {sync}"
                ));
            }
        }
        // Wave's search is a loose filter in its own sort order, so a search
        // without a sort key ranks its matches by name here.
        match (order, options.search()) {
            (Some(order), _) => repos::sort(&mut data, order),
            (None, Some(search)) => repos::sort_by_name_match(&mut data, search),
            (None, None) => {}
        }
        let total = data.len() as u64;
        let offset = usize::try_from(u64::from(options.page - 1) * u64::from(options.limit))
            .unwrap_or(usize::MAX);
        Ok(RepoListing {
            data: data
                .into_iter()
                .skip(offset)
                .take(options.limit as usize)
                .collect(),
            as_of: catalogue.as_of,
            partial,
            warnings,
            total,
            total_exact,
        })
    }

    /// Every repository matching the options' search and languages. Wave pins
    /// some repositories ahead of its `sortBy` key, so no upstream page is a
    /// globally sorted one: all of them are fetched and cached together for
    /// the listing TTL, independent of sort, limit, and page.
    fn repo_catalogue(
        &mut self,
        program_id: &str,
        options: &RepoOptions,
    ) -> Result<Refresh<RepoCatalogue>> {
        let mut query = RepoQuery {
            search: options.search().map(str::to_owned),
            languages: repo_languages(&options.languages),
            // The key only fixes the fetch order: the busiest repositories
            // come first, should the budget run out before the last page.
            sort: Some(RepoSort::Issues),
            limit: PAGE_LIMIT,
            page: 1,
        };
        let key = |kind: &str| {
            serde_json::to_string(&(kind, program_id, &query.search, &query.languages))
        };
        let (key, unfinished_key, counter_key) = (
            key("catalogue")?,
            key("unfinished-catalogue")?,
            key("catalogue-generation")?,
        );
        // Publishing a complete catalogue also retires its progress. Read
        // both rows together so a concurrent publication cannot hide both.
        let snapshot = self.store.read_snapshot()?;
        let cached: Option<Cached<RepoCatalogue>> = self.store.cached_repo_listing(&key)?;
        let mut unfinished: Option<Cached<RepoCatalogue>> =
            self.store.cached_repo_listing(&unfinished_key)?;
        snapshot.commit()?;
        let now = Utc::now();
        let ttl = self.config.listing_ttl;
        // How the fetch of this run ended, if it ran.
        let mut ended = None;
        let as_of = cached.as_ref().map(|value| value.fetched_at);
        let complete_generation = cached.as_ref().map(|value| value.data.generation);
        // Pages fetched within one TTL by a refresh later than the complete
        // catalogue belong to the same listing, so a budget-limited fetch
        // continues instead of starting over.
        let continues = |progress: &Cached<RepoCatalogue>| {
            options.freshness != Freshness::Fresh
                && !is_stale(Some(progress.fetched_at), ttl, now)
                && complete_generation.is_none_or(|complete| progress.data.generation > complete)
        };
        // An online run finishes such a refresh even within the TTL of the
        // complete catalogue it supersedes.
        let unfinished_refresh =
            options.freshness != Freshness::Offline && unfinished.as_ref().is_some_and(continues);
        if options.freshness.allows_fetch(as_of, ttl, now) || unfinished_refresh {
            let resumed = unfinished
                .take_if(|progress| continues(progress))
                .map(|progress| (progress.data, progress.fetched_at));
            let (mut catalogue, started_at) = match resumed {
                Some(resumed) => resumed,
                None => {
                    let generation = self.store.next_repo_generation(
                        &counter_key,
                        [&key, &unfinished_key],
                        now,
                    )?;
                    let fresh = RepoCatalogue {
                        generation,
                        ..RepoCatalogue::default()
                    };
                    (fresh, now)
                }
            };
            let mut seen: HashSet<String> =
                catalogue.data.iter().filter_map(repo_identity).collect();
            let mut idle_pages = 0;
            let end = loop {
                query.page = catalogue
                    .pages
                    .checked_add(1)
                    .context("repository catalogue page limit reached")?;
                let Some(result) = self.request(|source| source.program_repos(program_id, &query))
                else {
                    break Ok(CatalogueEnd::Budget);
                };
                let page = match result {
                    Ok(page) => page,
                    Err(error) => break Err(error),
                };
                self.store
                    .save_repo_ids(program_id, &page.data, Utc::now())?;
                let listed = catalogue.data.len();
                // Wave can move a repository to a later page between requests.
                for record in page.data {
                    if repo_identity(&record).is_none_or(|id| seen.insert(id)) {
                        catalogue.data.push(record);
                    }
                }
                catalogue.total = page.total.or(catalogue.total);
                catalogue.pages = query.page;
                let short = catalogue
                    .total
                    .is_some_and(|total| (catalogue.data.len() as u64) < total);
                if page.next_cursor.is_none() {
                    break Ok(if short {
                        CatalogueEnd::Short
                    } else {
                        CatalogueEnd::Complete
                    });
                }
                if catalogue.data.len() > listed {
                    idle_pages = 0;
                } else if catalogue.total.is_some() && !short {
                    // Wave's count is reached; its extra pages repeat it.
                    break Ok(CatalogueEnd::Complete);
                } else {
                    // Later pages may still hold the missing repositories,
                    // but a listing that never ends must stop.
                    idle_pages += 1;
                    if idle_pages == REPO_IDLE_PAGES {
                        break Ok(CatalogueEnd::Idle);
                    }
                }
            };
            if matches!(end, Ok(CatalogueEnd::Complete)) {
                let published = self.store.publish_repo_catalogue(
                    &key,
                    &unfinished_key,
                    catalogue.generation,
                    catalogue,
                    started_at,
                )?;
                return Ok(Refresh::fetched(published.data, published.fetched_at));
            }
            if catalogue.pages > 0 {
                self.store
                    .save_repo_progress(&unfinished_key, &catalogue, started_at)?;
                unfinished = Some(Cached {
                    data: catalogue,
                    fetched_at: started_at,
                });
            }
            ended = Some(end?);
        }
        let budget = ended == Some(CatalogueEnd::Budget);
        // Pages that listed nothing still show a refresh that ran.
        let progress = unfinished.filter(|progress| progress.data.pages > 0);
        // Whether this run saved that progress, so a rerun continues it.
        let resumable = ended.is_some() && progress.is_some();
        // --fresh always starts over, so only a plain rerun resumes.
        let rerun = if options.freshness == Freshness::Fresh {
            "rerun without --fresh"
        } else {
            "rerun"
        };
        // Why the fetch stopped; `covered` says the listing holds only these.
        let stopped = |progress: &Cached<RepoCatalogue>, covered: bool| {
            let listed = progress.data.data.len();
            let of_total = progress
                .data
                .total
                .map_or_else(String::new, |total| format!(" of {total}"));
            let covered = if covered {
                format!("; sorting and paging cover only those {listed}")
            } else {
                String::new()
            };
            match ended {
                Some(CatalogueEnd::Idle) => format!(
                    "Wave listed {REPO_IDLE_PAGES} pages in a row without a new repository but reports more after listing {listed} repositories{covered}; {rerun} to continue"
                ),
                Some(CatalogueEnd::Short) => format!(
                    "Wave counts {} matching repositories but listed {listed}{covered}; its pages may have shifted during the fetch, so rerun with --fresh to list them again",
                    progress.data.total.unwrap_or_default()
                ),
                _ => format!(
                    "request budget reached after listing {listed}{of_total} repositories{covered}; {rerun} to continue, or raise --max-requests"
                ),
            }
        };
        // A complete catalogue, even a stale one, beats an unfinished fetch.
        if cached.is_none() {
            if let Some(progress) = progress {
                let listed = progress.data.data.len();
                let of_total = progress
                    .data
                    .total
                    .map_or_else(String::new, |total| format!(" of {total}"));
                let mut warnings = Vec::new();
                if resumable {
                    warnings.push(stopped(&progress, true));
                } else {
                    if budget {
                        warnings.push(
                            "request budget reached before refreshing repository listing".into(),
                        );
                    }
                    warnings.push(format!(
                        "only {listed}{of_total} repositories of an unfinished listing are cached; sorting and paging cover only those {listed}"
                    ));
                }
                return Ok(Refresh {
                    data: RepoCatalogue {
                        unfinished: true,
                        ..progress.data
                    },
                    as_of: Some(progress.fetched_at),
                    partial: true,
                    warnings,
                });
            }
        }
        let mut listing = cached_value(
            cached,
            RepoCatalogue::default(),
            budget,
            "repository listing",
            ttl,
            now,
        );
        if let Some(progress) = progress.filter(|_| resumable) {
            // The older complete catalogue stands in until the refresh ends.
            listing.partial = true;
            if !budget {
                listing.warnings.push(
                    "the repository listing refresh did not finish; serving the previous listing"
                        .into(),
                );
            }
            listing.warnings.push(format!(
                "the unfinished refresh: {}",
                stopped(&progress, false)
            ));
        }
        Ok(listing)
    }

    /// Learn the UUID of a single `--repo` so the listing can push `repoId`
    /// instead of scanning the whole program. In order of cost: the cached
    /// UUID, the UUID on a cached Wave issue of the repository, Wave's
    /// repository search, then (as that search is fuzzy and misses
    /// repositories in the program) Wave's issues, by a search for the
    /// repository's name and the first page of the program's issues. A
    /// repository is refused as outside the program only when a complete
    /// catalogue of the program's repositories, cached within the listing
    /// TTL, lacks it; otherwise an unresolved repository is reported, and
    /// its listing skipped, with a warning that says why.
    fn resolve_repo(
        &mut self,
        program_id: &str,
        program_slug: &str,
        filter: &Filter,
        freshness: Freshness,
    ) -> Result<RepoResolution> {
        let Some(repo) = filter.repos.first() else {
            return Ok(RepoResolution::default());
        };
        if freshness == Freshness::Offline
            || !single_repo(filter)
            || self.store.repo_id(program_id, repo)?.is_some()
        {
            return Ok(RepoResolution::default());
        }
        if let Some((id, served_at)) = self.store.cached_issue_repo_id(program_id, repo)? {
            // Wave vouched for this UUID when it served the issue, not now:
            // only a recent confirmation by Wave may settle an absence.
            self.store.save_repo_id(program_id, repo, &id, served_at)?;
            return Ok(RepoResolution::default());
        }
        let slug = program_slug.trim().to_ascii_lowercase();
        if self.catalogue_lacks(program_id, repo, freshness)? {
            bail!(not_in_program(repo, &slug));
        }
        let affordable = self.remaining() >= REPO_LOOKUP_MIN_BUDGET;
        let why = match self.search_repo_id(program_id, repo, REPO_LOOKUP_MIN_BUDGET)? {
            RepoSearch::Found => return Ok(RepoResolution::default()),
            RepoSearch::TooSmall => {
                return Ok(RepoResolution {
                    stopped: Some(self.lookup_stopped(repo, affordable, freshness)),
                    ..RepoResolution::warn(format!(
                        "request budget too small to resolve repository {repo}; filtering the program-wide listing locally"
                    ))
                })
            }
            RepoSearch::Budget => {
                return Ok(RepoResolution {
                    stopped: Some(self.lookup_stopped(repo, affordable, freshness)),
                    ..RepoResolution::warn(format!(
                        "request budget reached before resolving repository {repo}; filtering the program-wide listing locally"
                    ))
                })
            }
            // The lookup only narrows the scope; an unexpected response from
            // the undocumented endpoint must not block the listing itself.
            RepoSearch::Failed(error) => {
                return Ok(RepoResolution::warn(format!(
                    "could not resolve repository {repo} ({error:#}); filtering the program-wide listing locally"
                )))
            }
            // The repository is in the program, but Wave omitted its UUID.
            RepoSearch::NoUuid => {
                return Ok(RepoResolution::warn(format!(
                    "Wave listed repository {repo} without its UUID; filtering the program-wide listing locally"
                )))
            }
            // A miss of the fuzzy search is never evidence of absence.
            RepoSearch::Absent => "Wave's repository search did not list it".to_owned(),
            RepoSearch::Unfinished => format!(
                "it was not among the first {REPO_LOOKUP_PAGES} pages of Wave's repository search"
            ),
        };
        let tried = match self.repo_from_issues(program_id, repo, REPO_LOOKUP_MIN_BUDGET)? {
            RepoEvidence::Found => return Ok(RepoResolution::default()),
            RepoEvidence::Budget => {
                "the request budget ran out before its Wave issues were searched".to_owned()
            }
            RepoEvidence::Unknown(tried, _) => tried,
        };
        Ok(RepoResolution {
            warnings: vec![unresolved_repo(repo, &slug, &why, &tried)],
            unresolved: true,
            stopped: None,
        })
    }

    /// The error of a run whose budget ended the lookup of `repo`, `started`
    /// or not. The same cap gets further only when this run spent it on
    /// records the next one reads from the cache, before the lookup.
    fn lookup_stopped(&self, repo: &str, started: bool, freshness: Freshness) -> String {
        let cap = self.config.max_requests;
        let used = cap.saturating_sub(self.remaining());
        let larger = (used + REPO_LOOKUP_MAX_BUDGET).next_multiple_of(10);
        let step = if started { "finding" } else { "looking up" };
        let retry = if !started && cap >= REPO_LOOKUP_MIN_BUDGET && freshness != Freshness::Fresh {
            format!(
                "rerun the same command to continue from the saved cache, or rerun with --max-requests {larger}"
            )
        } else {
            format!("rerun with --max-requests {larger}")
        };
        format!(
            "the request budget of {cap} ran out before {step} repository {repo} in Wave, so its issues could not be listed; {retry}"
        )
    }

    /// Whether a complete catalogue of the program's repositories, cached
    /// within the listing TTL, lacks `repo`. A `--fresh` run trusts none.
    fn catalogue_lacks(&self, program_id: &str, repo: &str, freshness: Freshness) -> Result<bool> {
        if freshness == Freshness::Fresh {
            return Ok(false);
        }
        let key = serde_json::to_string(&(
            "catalogue",
            program_id,
            &None::<String>,
            &Vec::<String>::new(),
        ))?;
        let Some(cached) = self.store.cached_repo_listing::<RepoCatalogue>(&key)? else {
            return Ok(false);
        };
        let catalogue = &cached.data;
        let complete = catalogue
            .total
            .is_some_and(|total| catalogue.data.len() as u64 >= total);
        Ok(complete
            && !is_stale(Some(cached.fetched_at), self.config.listing_ttl, Utc::now())
            && !catalogue.data.iter().any(|record| {
                repo_name(record).is_some_and(|name| name.eq_ignore_ascii_case(repo))
            }))
    }

    /// Looks for a Wave issue of `repo`, which carries the repository's
    /// UUID: a Wave issue search by the repository's name (Wave matches it
    /// in issue text), then the first page of the program's issues. A match
    /// must name exactly this repository and program; its UUID is cached.
    /// Before every request, at least `min_budget` requests must remain.
    fn repo_from_issues(
        &mut self,
        program_id: &str,
        repo: &str,
        min_budget: u64,
    ) -> Result<RepoEvidence> {
        let name = repo.rsplit('/').next().unwrap_or(repo);
        let program_wide = RemoteQuery {
            program_id: program_id.to_owned(),
            sort_by: Some("updatedAt".into()),
            sort_order: Some("desc".into()),
            limit: PAGE_LIMIT,
            ..RemoteQuery::default()
        };
        let search = RemoteQuery {
            search: Some(name.to_owned()),
            ..program_wide.clone()
        };
        let mut tried = Vec::new();
        let mut answered = true;
        for (query, pages, what) in [
            (
                &search,
                REPO_ISSUE_SEARCH_PAGES,
                format!("a Wave issue search for {name}"),
            ),
            (
                &program_wide,
                1,
                "the first page of the program's Wave issues".to_owned(),
            ),
        ] {
            let mut cursor: Option<String> = None;
            let mut seen = HashSet::new();
            let mut outcome = format!("{what} did not list any of its issues");
            for _ in 0..pages {
                if self.remaining() < min_budget {
                    return Ok(RepoEvidence::Budget);
                }
                let Some(result) =
                    self.request(|source| source.issues_page(query, cursor.as_deref()))
                else {
                    return Ok(RepoEvidence::Budget);
                };
                let page = match result {
                    Ok(page) => page,
                    Err(error) => {
                        outcome = format!("{what} failed ({error:#})");
                        answered = false;
                        break;
                    }
                };
                let found = page.data.iter().find_map(|issue| {
                    let same = repo_name(issue)
                        .is_some_and(|found| found.eq_ignore_ascii_case(repo))
                        && issue["waveProgramId"]
                            .as_str()
                            .is_none_or(|id| id == program_id);
                    let id = issue["repo"]["id"]
                        .as_str()
                        .or_else(|| issue["repoId"].as_str())
                        .filter(|id| !id.is_empty());
                    id.filter(|_| same)
                });
                if let Some(id) = found {
                    let id = id.to_owned();
                    self.store.save_repo_id(program_id, repo, &id, Utc::now())?;
                    return Ok(RepoEvidence::Found);
                }
                match page.next_cursor {
                    Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                    _ => break,
                }
            }
            tried.push(outcome);
        }
        Ok(RepoEvidence::Unknown(tried.join(", and "), answered))
    }

    /// Confirms the cached UUID of a single `--repo` whose repository-scoped
    /// listing came back without any issue of that repository: a UUID that
    /// Wave no longer uses selects nothing, which would read as a complete,
    /// empty listing. Runs at most once per repository and run, and only
    /// when the UUID was not learned or confirmed within the listing TTL.
    /// A recheck that could not confirm it is recorded; with
    /// `honor_attempt`, one recorded within the listing TTL is not repeated.
    fn recheck_repo_id(
        &mut self,
        program_id: &str,
        repo: &str,
        cached_id: &str,
        honor_attempt: bool,
    ) -> Result<Recheck> {
        let now = Utc::now();
        let ttl = self.config.listing_ttl;
        if !is_stale(self.store.repo_id_fetched_at(program_id, repo)?, ttl, now) {
            return Ok(Recheck {
                confirmed: true,
                ..Recheck::default()
            });
        }
        let key = format!("{program_id}\n{}", repo.to_ascii_lowercase());
        if !self.rechecked_repos.insert(key) {
            return Ok(Recheck::default());
        }
        let attempt_key = recheck_key(program_id, repo);
        if honor_attempt {
            let attempt = self.store.cached_repo_listing::<Value>(&attempt_key)?;
            if attempt.is_some_and(|attempt| {
                attempt.data["id"] == cached_id && !is_stale(Some(attempt.fetched_at), ttl, now)
            }) {
                return Ok(Recheck {
                    note: Some(format!(
                        "the listing under repository {repo}'s cached Wave UUID held none of its issues, and a recheck within listing_ttl could not confirm the UUID; it is not repeated until listing_ttl passes, so this empty result stands as the best evidence. Confirm the UUID with `dwave issue show {repo}#N` (N: one of its issue numbers)"
                    )),
                    ..Recheck::default()
                });
            }
        }
        let budget = || {
            Some((
                "the request budget ran out before it was rechecked".to_owned(),
                false,
            ))
        };
        // The reason it is unconfirmed, and whether the attempt settles it
        // until the listing TTL passes (a spent budget or a failed request
        // does not).
        let why = match self.search_repo_id(program_id, repo, 1)? {
            RepoSearch::Found => None,
            RepoSearch::TooSmall | RepoSearch::Budget => budget(),
            RepoSearch::Failed(error) => Some((
                format!("Wave's repository search failed ({error:#})"),
                false,
            )),
            RepoSearch::NoUuid => Some((
                "Wave listed the repository without its UUID".to_owned(),
                true,
            )),
            RepoSearch::Absent | RepoSearch::Unfinished => {
                match self.repo_from_issues(program_id, repo, 1)? {
                    RepoEvidence::Found => None,
                    RepoEvidence::Budget => budget(),
                    RepoEvidence::Unknown(tried, answered) => Some((
                        format!("Wave's repository search did not list it, and {tried}"),
                        answered,
                    )),
                }
            }
        };
        let current = self.store.repo_id(program_id, repo)?;
        if current.as_deref().is_some_and(|id| id != cached_id) {
            return Ok(Recheck {
                changed: true,
                ..Recheck::default()
            });
        }
        let Some((why, settled)) = why else {
            return Ok(Recheck {
                confirmed: true,
                ..Recheck::default()
            });
        };
        if settled {
            self.store.save_repo_listing(
                &attempt_key,
                &serde_json::json!({ "repo": repo, "id": cached_id }),
                now,
            )?;
        }
        Ok(Recheck {
            warning: Some(format!(
                "the listing under repository {repo}'s cached Wave UUID held none of its issues, and the UUID could not be rechecked: {why}; the result may be incomplete. Confirm the UUID with `dwave issue show {repo}#N` (N: one of its issue numbers)"
            )),
            ..Recheck::default()
        })
    }

    /// Searches the program's repositories for `repo` and caches the UUIDs
    /// of every repository it reads. Before every search page, at least
    /// `min_budget` requests must remain, so that what the UUID is for can
    /// still run.
    fn search_repo_id(
        &mut self,
        program_id: &str,
        repo: &str,
        min_budget: u64,
    ) -> Result<RepoSearch> {
        let mut query = RepoQuery {
            search: Some(repo.to_owned()),
            limit: PAGE_LIMIT,
            page: 1,
            ..RepoQuery::default()
        };
        while query.page <= REPO_LOOKUP_PAGES {
            if self.remaining() < min_budget {
                return Ok(RepoSearch::TooSmall);
            }
            let Some(result) = self.request(|source| source.program_repos(program_id, &query))
            else {
                return Ok(RepoSearch::Budget);
            };
            let mut page = match result {
                Ok(page) => page,
                Err(error) => return Ok(RepoSearch::Failed(error)),
            };
            // The endpoint is program-scoped. Do not learn a mapping from
            // a record that explicitly names a different program.
            page.data.retain(|record| {
                record
                    .get("waveProgramId")
                    .is_none_or(|id| id == program_id)
            });
            self.store
                .save_repo_ids(program_id, &page.data, Utc::now())?;
            let mut named = page
                .data
                .iter()
                .filter(|record| {
                    repo_name(record).is_some_and(|name| name.eq_ignore_ascii_case(repo))
                })
                .peekable();
            if named.peek().is_some() {
                return Ok(
                    if named.any(|record| {
                        record["repo"]["id"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty())
                    }) {
                        RepoSearch::Found
                    } else {
                        RepoSearch::NoUuid
                    },
                );
            }
            if page.next_cursor.is_none() {
                return Ok(RepoSearch::Absent);
            }
            query.page += 1;
        }
        Ok(RepoSearch::Unfinished)
    }

    /// The Wave records of GitHub issues, one result per reference, in
    /// order. A cached record answers without a request (at any age,
    /// unless `freshness` is [`Freshness::Fresh`]). The rest are fetched
    /// per repository: its UUID (cached, or one repository search), then
    /// pages of the repository's Wave issues in every state until each
    /// wanted issue is found, so issues in one repository share requests.
    /// Wave's repository search is fuzzy and misses repositories that are
    /// in the program, so when it does not yield the UUID (or the
    /// repository's listing cannot settle an issue), the issues are looked
    /// up one at a time as `dwave issue show OWNER/REPO#N` does: by GitHub
    /// title, then the first page of the program's issues, with one page
    /// of title fragment results as a last resort. A found issue
    /// carries its repository's UUID, so the repository's other issues are
    /// then listed. An issue is [`WaveLookup::NotInWave`] only on definite
    /// evidence (see there); that evidence is cached and trusted for
    /// `listing_ttl` (offline, at any age).
    pub fn issues_by_github(
        &mut self,
        program_slug: &str,
        references: &[(String, u64)],
        freshness: Freshness,
    ) -> Result<GitHubLookup> {
        let lookup = self.issues_by_github_detailed(program_slug, None, references, freshness)?;
        Ok(GitHubLookup {
            results: lookup
                .results
                .into_iter()
                .map(|row| (row.how, row.issue))
                .collect(),
            warnings: lookup.warnings,
        })
    }

    /// Like [`Self::issues_by_github`], with each issue's fetch time and any
    /// refresh failure that left it cached. Pass the program ID resolved for
    /// this slug in this run to reuse it even under [`Freshness::Fresh`].
    pub fn issues_by_github_detailed(
        &mut self,
        program_slug: &str,
        resolved_program_id: Option<&str>,
        references: &[(String, u64)],
        freshness: Freshness,
    ) -> Result<DetailedGitHubLookup> {
        self.lookup_by_github(
            program_slug,
            resolved_program_id,
            references,
            freshness,
            false,
        )
    }

    /// Change tracking needs recent Wave records. Refresh expired entries
    /// in the same repository batches as misses, preserving the ordinary
    /// application's cache policy for callers of `issues_by_github_detailed`.
    pub fn issues_by_github_recent(
        &mut self,
        program_slug: &str,
        program_id: &str,
        references: &[(String, u64)],
        freshness: Freshness,
    ) -> Result<DetailedGitHubLookup> {
        self.lookup_by_github(program_slug, Some(program_id), references, freshness, true)
    }

    fn lookup_by_github(
        &mut self,
        program_slug: &str,
        resolved_program_id: Option<&str>,
        references: &[(String, u64)],
        freshness: Freshness,
        recent: bool,
    ) -> Result<DetailedGitHubLookup> {
        let slug = program_slug.trim().to_ascii_lowercase();
        let now = Utc::now();
        let mut lookup = DetailedGitHubLookup {
            results: vec![WaveIssueLookup::missing(WaveLookup::SkippedOffline); references.len()],
            warnings: Vec::new(),
        };
        let cached_program = match resolved_program_id {
            Some(id) => Some(id.to_owned()),
            None => self
                .store
                .cached_program(&slug)?
                .and_then(|program| record_id(&program.data).ok().map(str::to_owned)),
        };
        let mut pending = Vec::new();
        let mut fallback = vec![None; references.len()];
        // In a change check an offline cache miss is preferable to an
        // expired absence establishing that a row occupies no slot.
        let absence_policy = if recent && freshness == Freshness::Offline {
            Freshness::Default
        } else {
            freshness
        };
        for (index, (repo, number)) in references.iter().enumerate() {
            let absent = match &cached_program {
                Some(program_id) => self
                    .store
                    .cached_repo_listing::<Value>(&absence_key(program_id, repo, *number))?,
                None => None,
            };
            // Only a record of the selected program counts: one of another
            // program, or one whose program cannot be checked, is a miss.
            // Evidence of absence newer than a cached record supersedes it.
            let cached = match &cached_program {
                Some(program_id) => self
                    .store
                    .cached_program_issue_by_github(program_id, repo, *number)?
                    .filter(|cached| matches_reference(&cached.data, program_id, repo, *number)),
                None => None,
            };
            let cached = cached.filter(|cached| {
                absent
                    .as_ref()
                    .is_none_or(|absent| absent.fetched_at < cached.fetched_at)
            });
            if let Some(cached) = cached {
                if freshness != Freshness::Fresh
                    && !(recent && is_stale(Some(cached.fetched_at), self.config.issue_ttl, now))
                {
                    lookup.results[index] = WaveIssueLookup::record(WaveLookup::Cached, cached);
                    continue;
                }
                fallback[index] = Some(cached);
            }
            if fallback[index].is_none()
                && absent.is_some_and(|absent| {
                    !absence_policy.allows_fetch(
                        Some(absent.fetched_at),
                        self.config.listing_ttl,
                        now,
                    )
                })
            {
                lookup.results[index] = WaveIssueLookup::missing(WaveLookup::NotInWave);
                continue;
            }
            if freshness == Freshness::Offline {
                continue;
            }
            pending.push(index);
        }
        if !pending.is_empty() {
            self.fetch_by_github(
                &slug,
                resolved_program_id,
                references,
                &pending,
                freshness,
                &mut lookup,
            )?;
        }
        // A run that could not refresh a cached record still shows it.
        let mut kept = 0;
        for (row, cached) in lookup.results.iter_mut().zip(fallback) {
            if let (
                WaveLookup::SkippedBudget | WaveLookup::Error | WaveLookup::SkippedOffline,
                Some(cached),
            ) = (row.how, cached)
            {
                *row = WaveIssueLookup {
                    fallback: Some(row.how),
                    ..WaveIssueLookup::record(WaveLookup::Cached, cached)
                };
                kept += 1;
            }
        }
        if kept > 0 {
            lookup.warnings.push(format!(
                "{kept} issue(s) show cached Wave details because they could not be refreshed"
            ));
        }
        Ok(lookup)
    }

    fn fetch_by_github(
        &mut self,
        slug: &str,
        resolved_program_id: Option<&str>,
        references: &[(String, u64)],
        pending: &[usize],
        freshness: Freshness,
        lookup: &mut DetailedGitHubLookup,
    ) -> Result<()> {
        let mark = |lookup: &mut DetailedGitHubLookup, indexes: &[usize], how: WaveLookup| {
            for index in indexes {
                lookup.results[*index] = WaveIssueLookup::missing(how);
            }
        };
        let program_id = match resolved_program_id {
            Some(id) => id.to_owned(),
            None => match self.program(slug, freshness) {
                Ok(program) if program.data.is_null() => {
                    mark(lookup, pending, WaveLookup::SkippedBudget);
                    return Ok(());
                }
                Ok(program) => record_id(&program.data)?.to_owned(),
                Err(error) => {
                    lookup
                        .warnings
                        .push(format!("could not read the Wave program {slug}: {error:#}"));
                    mark(lookup, pending, WaveLookup::Error);
                    return Ok(());
                }
            },
        };
        let mut repos: Vec<(String, Vec<usize>)> = Vec::new();
        for index in pending {
            let repo = &references[*index].0;
            match repos
                .iter_mut()
                .find(|(known, _)| known.eq_ignore_ascii_case(repo))
            {
                Some((_, indexes)) => indexes.push(*index),
                None => repos.push((repo.clone(), vec![*index])),
            }
        }
        // The first page of the program's issues is read at most once.
        let mut program_page = ProgramPage::Unread;
        for (repo, indexes) in repos {
            let indexes =
                self.use_program_page(&program_id, &program_page, references, indexes, lookup)?;
            if indexes.is_empty() {
                continue;
            }
            let mut repo_id = self.store.repo_id(&program_id, &repo)?;
            // Why the issues are looked up one at a time, for warnings.
            let mut why = format!("the Wave UUID of repository {repo} is not known");
            if repo_id.is_none() {
                // Wave's repository search is fuzzy and can miss a repository
                // in the program: a miss is never evidence of absence.
                match self.search_repo_id(&program_id, &repo, GITHUB_LOOKUP_MIN_BUDGET)? {
                    RepoSearch::Found => repo_id = self.store.repo_id(&program_id, &repo)?,
                    RepoSearch::TooSmall | RepoSearch::Budget => {
                        mark(lookup, &indexes, WaveLookup::SkippedBudget);
                        continue;
                    }
                    RepoSearch::Absent => {
                        why = format!("Wave's repository search did not list {repo}");
                    }
                    RepoSearch::NoUuid => {
                        why = format!("Wave listed repository {repo} without its UUID");
                    }
                    RepoSearch::Unfinished => {
                        why = format!(
                            "repository {repo} was not among the first {REPO_LOOKUP_PAGES} pages of Wave's repository search"
                        );
                    }
                    RepoSearch::Failed(error) => {
                        why = format!("Wave's repository search failed for {repo} ({error:#})");
                    }
                }
            }
            let mut rest = indexes;
            let mut listed = false;
            while !rest.is_empty() {
                if let Some(id) = repo_id.clone().filter(|_| !listed) {
                    listed = true;
                    rest =
                        self.list_repo_issues(&program_id, &repo, &id, references, rest, lookup)?;
                    why = format!(
                        "the listing of {repo}'s Wave issues lacked it but could not prove it absent"
                    );
                    continue;
                }
                let index = rest.remove(0);
                let number = references[index].1;
                let unread = matches!(program_page, ProgramPage::Unread);
                let result =
                    self.search_reference(&program_id, &repo, number, &mut program_page)?;
                // The last request may have loaded this page but left no
                // budget for a fragment search. Keep its other matches.
                if unread && !matches!(program_page, ProgramPage::Unread) {
                    rest = self.use_program_page(
                        &program_id,
                        &program_page,
                        references,
                        rest,
                        lookup,
                    )?;
                }
                match result {
                    ReferenceSearch::Found(issue) => {
                        lookup.results[index] = WaveIssueLookup::record(WaveLookup::Fetched, issue);
                    }
                    ReferenceSearch::Absent => {
                        self.save_absence(&program_id, &repo, number)?;
                        lookup.results[index] = WaveIssueLookup::missing(WaveLookup::NotInWave);
                    }
                    ReferenceSearch::Budget => {
                        lookup.results[index] = WaveIssueLookup::missing(WaveLookup::SkippedBudget);
                        mark(lookup, &rest, WaveLookup::SkippedBudget);
                        rest.clear();
                    }
                    ReferenceSearch::Unknown(tried) => {
                        lookup.warnings.push(format!(
                            "could not find {repo}#{number} on Wave: {why}, and {tried}; try `dwave issue show {repo}#{number}`"
                        ));
                        lookup.results[index] = WaveIssueLookup::missing(WaveLookup::Error);
                    }
                }
                // A hit can also correct a stale mapping. The remaining
                // references then share a listing under the new UUID.
                let current = self.store.repo_id(&program_id, &repo)?;
                if current != repo_id {
                    repo_id = current;
                    listed = false;
                }
            }
        }
        Ok(())
    }

    /// Settle known references before spending any more requests or marking
    /// the rest over budget. Only a complete page can establish absence.
    fn use_program_page(
        &mut self,
        program_id: &str,
        page: &ProgramPage,
        references: &[(String, u64)],
        indexes: Vec<usize>,
        lookup: &mut DetailedGitHubLookup,
    ) -> Result<Vec<usize>> {
        if matches!(page, ProgramPage::Unread) {
            return Ok(indexes);
        }
        let mut rest = Vec::new();
        for index in indexes {
            let (repo, number) = &references[index];
            if let Some(issue) = page.find(program_id, repo, *number) {
                self.store.upsert_issue_for_program(
                    &issue.data,
                    Some(program_id),
                    issue.fetched_at,
                )?;
                lookup.results[index] = WaveIssueLookup::record(WaveLookup::Fetched, issue);
            } else if matches!(page, ProgramPage::Complete(_)) {
                self.save_absence(program_id, repo, *number)?;
                lookup.results[index] = WaveIssueLookup::missing(WaveLookup::NotInWave);
            } else {
                rest.push(index);
            }
        }
        Ok(rest)
    }

    /// Looks up `repo#number` as `dwave issue show OWNER/REPO#N` does: a
    /// Wave search by its GitHub title, then the first page of the
    /// program's issues in every state, which proves absence when it is the
    /// whole program. That page is read once per run and kept; when it is
    /// the whole program, it alone answers later lookups. Only unresolved
    /// references get one more search with a shorter title fragment.
    fn search_reference(
        &mut self,
        program_id: &str,
        repo: &str,
        number: u64,
        program_page: &mut ProgramPage,
    ) -> Result<ReferenceSearch> {
        if self.remaining() < GITHUB_LOOKUP_MIN_BUDGET {
            return Ok(ReferenceSearch::Budget);
        }
        let query = RemoteQuery {
            program_id: program_id.to_owned(),
            sort_by: Some("updatedAt".into()),
            sort_order: Some("desc".into()),
            limit: PAGE_LIMIT,
            ..RemoteQuery::default()
        };
        let mut fragment = None;
        let mut tried = match self.request(|source| source.github_issue_title(repo, number)) {
            None => return Ok(ReferenceSearch::Budget),
            Some(Ok(Some(title))) => {
                fragment = title_fragment(&title);
                let search = RemoteQuery {
                    search: Some(title),
                    limit: 20,
                    ..query.clone()
                };
                match self.lookup_pages(&search, repo, number, 3) {
                    Ok(PageLookup::Found(issue)) => return Ok(ReferenceSearch::Found(issue)),
                    Ok(PageLookup::Budget) => return Ok(ReferenceSearch::Budget),
                    Ok(_) => "a Wave search by its GitHub title did not find it".to_owned(),
                    Err(error) => format!("a Wave search by its GitHub title failed ({error:#})"),
                }
            }
            Some(Ok(None)) => "GitHub gave no issue title to search Wave by".to_owned(),
            Some(Err(error)) => format!("the GitHub issue title lookup failed ({error:#})"),
        };
        if let ProgramPage::Unread = program_page {
            let Some(result) = self.request(|source| source.issues_page(&query, None)) else {
                return Ok(ReferenceSearch::Budget);
            };
            let fetched_at = Utc::now();
            *program_page = match result {
                Ok(page) => {
                    let mut listed = HashSet::new();
                    for issue in &page.data {
                        if lookup_identity(issue, program_id).is_some() {
                            listed.insert(record_id(issue)?);
                        }
                    }
                    // A page shorter than Wave's own count may have dropped
                    // the issue, so it is not the whole program.
                    // Without Wave's count, it proves nothing either.
                    let whole = page.next_cursor.is_none()
                        && listed.len() == page.data.len()
                        && page.total == Some(listed.len() as u64);
                    let issues = Cached {
                        data: page.data,
                        fetched_at,
                    };
                    if whole {
                        ProgramPage::Complete(issues)
                    } else {
                        ProgramPage::Partial(
                            "the first page of the program's Wave issues is not all of them"
                                .to_owned(),
                            issues,
                        )
                    }
                }
                Err(error) => ProgramPage::Partial(
                    format!("listing the program's Wave issues failed ({error:#})"),
                    Cached {
                        data: Vec::new(),
                        fetched_at,
                    },
                ),
            };
            if let Some(issue) = program_page.find(program_id, repo, number) {
                self.store.upsert_issue_for_program(
                    &issue.data,
                    Some(program_id),
                    issue.fetched_at,
                )?;
                return Ok(ReferenceSearch::Found(issue));
            }
            if matches!(program_page, ProgramPage::Complete(_)) {
                return Ok(ReferenceSearch::Absent);
            }
        }
        let ProgramPage::Partial(why, _) = program_page else {
            unreachable!("the program page was read above");
        };
        tried.push_str(", and ");
        tried.push_str(why);
        if let Some(fragment) = fragment {
            match self.search_fragment(program_id, repo, number, fragment) {
                Ok(PageLookup::Found(issue)) => return Ok(ReferenceSearch::Found(issue)),
                Ok(PageLookup::Budget) => return Ok(ReferenceSearch::Budget),
                Ok(_) => tried.push_str(", and a title fragment search did not find it"),
                Err(error) => {
                    tried.push_str(&format!(", and a title fragment search failed ({error:#})"))
                }
            }
        }
        Ok(ReferenceSearch::Unknown(tried))
    }

    /// One program-wide page in every state, even if an earlier search
    /// used a stale repository UUID. Let Wave rank matches by default:
    /// sorting by update time can bury closed issues under recent fuzzy
    /// hits. A search miss never proves absence.
    fn search_fragment(
        &mut self,
        program_id: &str,
        repo: &str,
        number: u64,
        fragment: String,
    ) -> Result<PageLookup> {
        let search = RemoteQuery {
            program_id: program_id.to_owned(),
            search: Some(fragment),
            limit: PAGE_LIMIT,
            ..RemoteQuery::default()
        };
        self.lookup_pages(&search, repo, number, 1)
    }

    /// Reads the Wave issues of one repository, in every state, until the
    /// wanted ones are found or the listing ends. A wanted issue the
    /// complete listing lacks is [`WaveLookup::NotInWave`] only when the
    /// listing showed issues of this repository (so the cached UUID still
    /// selects it) and as many issues as Wave counted; otherwise it is
    /// returned unsettled, for the caller to look up another way.
    fn list_repo_issues(
        &mut self,
        program_id: &str,
        repo: &str,
        repo_id: &str,
        references: &[(String, u64)],
        mut wanted: Vec<usize>,
        lookup: &mut DetailedGitHubLookup,
    ) -> Result<Vec<usize>> {
        let query = RemoteQuery {
            program_id: program_id.to_owned(),
            repo_id: Some(repo_id.to_owned()),
            sort_by: Some("updatedAt".into()),
            sort_order: Some("desc".into()),
            limit: PAGE_LIMIT,
            ..RemoteQuery::default()
        };
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        // Evidence that the listing is this repository's, and complete.
        let mut valid = true;
        let mut listed = HashSet::new();
        let mut total = None;
        let failed = loop {
            let Some(result) = self.request(|source| source.issues_page(&query, cursor.as_deref()))
            else {
                break WaveLookup::SkippedBudget;
            };
            let page = match result {
                Ok(page) => page,
                Err(error) => {
                    lookup.warnings.push(format!(
                        "could not list the Wave issues of {repo} ({error:#}); try `dwave issue show {repo}#{}`",
                        references[wanted[0]].1
                    ));
                    break WaveLookup::Error;
                }
            };
            let now = Utc::now();
            total = total.max(page.total);
            for issue in &page.data {
                let Some((name, number)) = lookup_identity(issue, program_id) else {
                    valid = false;
                    continue;
                };
                if !name.eq_ignore_ascii_case(repo) {
                    valid = false;
                    continue;
                }
                listed.insert(record_id(issue)?.to_owned());
                let (found, rest): (Vec<usize>, Vec<usize>) = wanted
                    .iter()
                    .partition(|index| references[**index].1 == number);
                if found.is_empty() {
                    continue;
                }
                self.store
                    .upsert_issue_for_program(issue, Some(program_id), now)?;
                for index in found {
                    lookup.results[index] = WaveIssueLookup::record(
                        WaveLookup::Fetched,
                        Cached {
                            data: issue.clone(),
                            fetched_at: now,
                        },
                    );
                }
                wanted = rest;
            }
            if wanted.is_empty() {
                return Ok(Vec::new());
            }
            match page.next_cursor {
                Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                Some(_) => {
                    lookup.warnings.push(format!(
                        "Wave returned a repeated cursor while listing the issues of {repo}"
                    ));
                    break WaveLookup::Error;
                }
                None => {
                    // An empty listing may come from a stale UUID, and one
                    // shorter than Wave's count (or without it) may have
                    // dropped rows.
                    if !valid || listed.is_empty() || total != Some(listed.len() as u64) {
                        return Ok(wanted);
                    }
                    // The whole repository was listed: these are not on Wave.
                    for index in &wanted {
                        let (repo, number) = &references[*index];
                        self.save_absence(program_id, repo, *number)?;
                        lookup.results[*index] = WaveIssueLookup::missing(WaveLookup::NotInWave);
                    }
                    return Ok(Vec::new());
                }
            }
        };
        for index in wanted {
            lookup.results[index] = WaveIssueLookup::missing(failed);
        }
        Ok(Vec::new())
    }

    /// Records that Wave has no `repo#number` in the program. A record of
    /// it cached before is left as it is: the listing that proved the
    /// absence never asked Wave about that UUID, so `issue show` and watch
    /// checks still do; [`Self::issues_by_github`] reads the newer absence
    /// over the older record.
    fn save_absence(&mut self, program_id: &str, repo: &str, number: u64) -> Result<()> {
        self.store.save_repo_listing(
            &absence_key(program_id, repo, number),
            &serde_json::json!({ "repo": repo, "number": number }),
            Utc::now(),
        )
    }

    pub fn issue(
        &mut self,
        reference: &str,
        freshness: Freshness,
        program_slug: &str,
    ) -> Result<Refresh<Option<Value>>> {
        match IssueReference::parse(reference)? {
            IssueReference::Id(id) => self.issue_by_id(&id, freshness),
            IssueReference::GitHub(repo, number) => {
                let slug = program_slug.trim().to_ascii_lowercase();
                if let Some(program) = self.store.cached_program(&slug)? {
                    let program_id = record_id(&program.data)?;
                    if let Some(id) = self
                        .store
                        .cached_issue_reference(program_id, &repo, number)?
                    {
                        let cached = self.issue_by_id(&id, freshness)?;
                        if let Some(issue) = &cached.data {
                            ensure!(
                                matches_reference(issue, program_id, &repo, number),
                                "Wave record does not match {repo}#{number} in {slug}"
                            );
                        }
                        // The issue may live on under a new Wave UUID, so a
                        // UUID Wave no longer has is not the last word.
                        if cached.data.is_some()
                            || cached.partial
                            || freshness == Freshness::Offline
                        {
                            return Ok(cached);
                        }
                    }
                }
                if freshness == Freshness::Offline {
                    return Ok(cached_value(
                        None,
                        None,
                        false,
                        "issue",
                        self.config.issue_ttl,
                        Utc::now(),
                    ));
                }

                self.find_github_issue(&repo, number, program_slug, freshness)
            }
        }
    }

    fn issue_by_id(&mut self, id: &str, freshness: Freshness) -> Result<Refresh<Option<Value>>> {
        let cached = self.store.cached_issue_status(id)?;
        let as_of = cached.as_ref().map(|value| value.fetched_at);
        let now = Utc::now();
        let ttl = self.config.issue_ttl;
        let refresh = freshness.allows_fetch(as_of, ttl, now);
        if refresh {
            if let Some(result) = self.request(|source| source.issue(id)) {
                let data = result?;
                let now = Utc::now();
                if let Some(issue) = &data {
                    if !record_id(issue)?.eq_ignore_ascii_case(id) {
                        bail!("Wave returned a different issue ID for {id}");
                    }
                    self.store.upsert_issue(issue, now)?;
                } else {
                    self.store.set_issue_missing(id, now)?;
                }
                return Ok(Refresh::fetched(data, now));
            }
        }
        if let Some(issue) = cached.as_ref().and_then(|row| row.data.as_ref()) {
            ensure!(
                record_id(issue)?.eq_ignore_ascii_case(id),
                "cached Wave issue ID does not match {id}"
            );
        }
        Ok(cached_value(cached, None, refresh, "issue", ttl, now))
    }

    fn find_github_issue(
        &mut self,
        repo: &str,
        number: u64,
        program_slug: &str,
        freshness: Freshness,
    ) -> Result<Refresh<Option<Value>>> {
        let mut program = self.program(program_slug, freshness)?;
        if program.data.is_null() {
            return Ok(Refresh {
                data: None,
                as_of: None,
                partial: true,
                warnings: program.warnings,
            });
        }
        let program_id = record_id(&program.data)?;
        let query = RemoteQuery {
            program_id: program_id.to_owned(),
            repo_id: self.store.repo_id(program_id, repo)?,
            sort_by: Some("updatedAt".into()),
            sort_order: Some("desc".into()),
            limit: PAGE_LIMIT,
            ..RemoteQuery::default()
        };

        // The issue number and repo are the identity. The public title is
        // only used to cheaply narrow Wave's fuzzy search.
        let mut fragment = None;
        match self.request(|source| source.github_issue_title(repo, number)) {
            Some(Ok(Some(title))) => {
                fragment = title_fragment(&title);
                let search = RemoteQuery {
                    search: Some(title),
                    limit: 20,
                    ..query.clone()
                };
                if let PageLookup::Found(issue) = self.lookup_pages(&search, repo, number, 3)? {
                    return Ok(lookup_refresh(Some(issue.data), program));
                }
            }
            Some(Err(error)) => program
                .warnings
                .push(format!("GitHub issue title lookup failed: {error}")),
            _ => {}
        }
        let max_pages = |engine: &Self, query: &RemoteQuery| {
            if query.repo_id.is_some() {
                engine.remaining()
            } else {
                1
            }
        };
        let mut found = self.lookup_pages(&query, repo, number, max_pages(self, &query))?;
        if let (PageLookup::NoRepoIssues { complete }, Some(cached_id)) = (&found, &query.repo_id) {
            // The cached repository UUID may be stale: recheck it, then
            // list under the current one, or else program-wide. A complete
            // listing under a confirmed UUID already proves the absence.
            let complete = *complete;
            let recheck = self.recheck_repo_id(program_id, repo, cached_id, false)?;
            program.warnings.extend(recheck.warning);
            found = if recheck.confirmed && complete {
                PageLookup::Absent
            } else {
                let retry = RemoteQuery {
                    repo_id: if recheck.changed {
                        self.store.repo_id(program_id, repo)?
                    } else {
                        None
                    },
                    ..query.clone()
                };
                self.lookup_pages(&retry, repo, number, max_pages(self, &retry))?
            };
        }
        match found {
            PageLookup::Found(issue) => return Ok(lookup_refresh(Some(issue.data), program)),
            PageLookup::Absent => return Ok(lookup_refresh(None, program)),
            PageLookup::NoRepoIssues { .. } | PageLookup::Budget | PageLookup::Unsettled => {}
        }
        if let Some(fragment) = fragment {
            match self.search_fragment(program_id, repo, number, fragment) {
                Ok(PageLookup::Found(issue)) => {
                    return Ok(lookup_refresh(Some(issue.data), program))
                }
                Err(error) => program
                    .warnings
                    .push(format!("Wave title fragment search failed: {error:#}")),
                _ => {}
            }
        }
        program.warnings.push(format!(
            "could not complete lookup for {repo}#{number}; use the Wave issue UUID or narrow to its Wave program"
        ));
        Ok(Refresh {
            data: None,
            as_of: None,
            partial: true,
            warnings: program.warnings,
        })
    }

    fn lookup_pages(
        &mut self,
        query: &RemoteQuery,
        repo: &str,
        number: u64,
        max_pages: u64,
    ) -> Result<PageLookup> {
        let mut seen = HashSet::new();
        let mut cursor = None;
        let mut listed = HashSet::new();
        let mut total = None;
        let mut own_issues = false;
        let mut valid = true;
        for _ in 0..max_pages {
            let Some(result) = self.request(|source| source.issues_page(query, cursor.as_deref()))
            else {
                return Ok(PageLookup::Budget);
            };
            let page = result?;
            total = total.max(page.total);
            for issue in page.data {
                let Some((name, n)) = lookup_identity(&issue, &query.program_id) else {
                    valid = false;
                    continue;
                };
                let same_repo = name.eq_ignore_ascii_case(repo);
                valid &= query.repo_id.is_none() || same_repo;
                own_issues |= same_repo;
                listed.insert(record_id(&issue)?.to_owned());
                if same_repo && n == number {
                    let now = Utc::now();
                    self.store
                        .upsert_issue_for_program(&issue, Some(&query.program_id), now)?;
                    // The issue carries its repository's current UUID.
                    if let Some(id) = issue["repo"]["id"]
                        .as_str()
                        .or_else(|| issue["repoId"].as_str())
                        .filter(|id| !id.is_empty())
                    {
                        self.store.save_repo_id(&query.program_id, repo, id, now)?;
                    }
                    return Ok(PageLookup::Found(Cached {
                        data: issue,
                        fetched_at: now,
                    }));
                }
            }
            match page.next_cursor {
                Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                Some(_) => bail!("Wave returned a repeated cursor during issue lookup"),
                None => {
                    // A repository listing without its issues may come from
                    // a stale UUID. One shorter than Wave's count, or
                    // without it, may have dropped the issue.
                    let complete = valid && total == Some(listed.len() as u64);
                    if query.repo_id.is_some() && !own_issues {
                        return Ok(PageLookup::NoRepoIssues { complete });
                    }
                    return Ok(if complete {
                        PageLookup::Absent
                    } else {
                        PageLookup::Unsettled
                    });
                }
            }
        }
        Ok(PageLookup::Unsettled)
    }

    /// The plan of a listing and what its next run would cost, from the cache
    /// alone: this never makes a request.
    pub fn explain(
        &self,
        program_slug: &str,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<Plan> {
        self.explain_within(program_slug, filter, options, self.remaining())
    }

    /// [`Self::explain`] for `--explain`: a scoped sync whose size the cache
    /// does not know is measured with the `limit=1` probe its full sync would
    /// send anyway, after the program record and `--repo` lookup that scope
    /// needs when they are not cached. All of it is stored, so the next run
    /// does not repeat these requests; for an empty scope the probe already
    /// is the sync. Returns the plan and any warnings.
    pub fn explain_measured(
        &mut self,
        program_slug: &str,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<(Plan, Vec<String>)> {
        // The explained run starts with this budget, whatever is spent here.
        // A wave selector already spent part of this invocation's budget
        // resolving the schedule. The next invocation gets the full cap.
        let budget = if filter.applicants_wave.is_some() {
            self.config.max_requests
        } else {
            self.remaining()
        };
        let spent_before = (self.calls, self.source.remaining_requests());
        let mut measured = Measured::default();
        let mut warnings = Vec::new();
        let mut plan = self.explain_within(program_slug, filter, options, budget)?;
        // A bound from a broader scope can be far above the real size.
        let unsized_full = |plan: &Plan| {
            options.freshness != Freshness::Offline
                && plan.mode == Mode::ScopedSync
                && plan.next_sync == Some(NextSync::Full)
                && matches!(plan.estimate_basis, None | Some(EstimateBasis::UpperBound))
        };
        if unsized_full(&plan) {
            let slug = program_slug.trim().to_ascii_lowercase();
            let resolved =
                self.resolve_scope(&slug, filter, options, &mut measured, &mut warnings)?;
            // The program or repository may select a scope that is already
            // cached or sized.
            plan = self.explain_within(program_slug, filter, options, budget)?;
            // A budget too small for the lookup here may still afford it in
            // the run, which would then sync another scope.
            let lookup_deferred =
                measured.repo_lookup == 0 && plan.next_run.is_some_and(|run| run.repo_lookup > 0);
            if resolved && unsized_full(&plan) && !lookup_deferred {
                self.measure_scope(&plan, &mut measured, &mut warnings)?;
                plan = self.explain_within(program_slug, filter, options, budget)?;
                if measured.probe && unsized_full(&plan) {
                    warnings.push("Wave did not report the size of this scope".into());
                }
            }
            measured.requests = match (spent_before.1, self.source.remaining_requests()) {
                (Some(before), Some(after)) => before.saturating_sub(after),
                _ => self.calls - spent_before.0,
            };
        }
        plan.measured = (measured.requests > 0).then_some(measured);
        if options.freshness != Freshness::Offline && plan.mode == Mode::ScopedSync {
            let state = self.store.scope_state(&scope_key(&plan)?)?;
            if state.is_some_and(|state| unverified_pr_filter(&plan.remote, &state)) {
                warnings.extend(
                    match plan.next_sync {
                        Some(NextSync::Full) => Some("the next run verifies it with a full sync instead of an incremental one"),
                        Some(NextSync::Incremental) => Some("the full sync that verifies it does not fit the request budget; the next run stays partial unless --max-requests is raised"),
                        _ => None,
                    }
                    .map(|next| {
                        let (name, _) = pr_filter_words(plan.remote.has_pr == Some(true));
                        format!("the cached listing cannot confirm Wave's {name} filter; {next}")
                    }),
                );
            }
        }
        Ok((plan, warnings))
    }

    /// Fetch what selects a never-synced scope, as a listing run does first:
    /// the program record when none is cached, then the `--repo` UUID. A
    /// failed program fetch becomes a warning; `false` then says the scope is
    /// still unknown and cannot be probed, as does a `--repo` that could be
    /// neither resolved nor proven absent (its warning says so).
    fn resolve_scope(
        &mut self,
        slug: &str,
        filter: &Filter,
        options: ListingOptions,
        measured: &mut Measured,
        warnings: &mut Vec<String>,
    ) -> Result<bool> {
        if self.store.cached_program(slug)?.is_none() {
            match self.program(slug, Freshness::Default) {
                Ok(program) if program.data.is_null() => warnings.push(
                    "request budget reached before the program record; the scope was not measured"
                        .into(),
                ),
                Ok(_) => measured.program = true,
                Err(error) => warnings.push(format!("could not measure this scope: {error:#}")),
            }
        }
        let Some(program) = self.store.cached_program(slug)? else {
            return Ok(false);
        };
        let program_id = record_id(&program.data)?.to_owned();
        let calls = self.calls;
        let resolution = self.resolve_repo(&program_id, slug, filter, options.freshness);
        measured.repo_lookup = self.calls - calls;
        let resolution = resolution?;
        warnings.extend(resolution.warnings);
        // A run lists nothing for an unresolved repository, so there is no
        // scope to measure.
        Ok(!resolution.unresolved)
    }

    /// Send the size probe of the explained scope and store its result, under
    /// the scope lock like the sync that will reuse it.
    fn measure_scope(
        &mut self,
        plan: &Plan,
        measured: &mut Measured,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let key = scope_key(plan)?;
        let Some(_guard) = self.store.lock_scope(&key, SCOPE_LOCK_WAIT)? else {
            warnings
                .push("another process is syncing this scope; its size was not measured".into());
            return Ok(());
        };
        let mut state = self.store.scope_state(&key)?.unwrap_or_default();
        let now = Utc::now();
        // Another process may have probed or started the sync meanwhile.
        if state.run.is_some() || !is_stale(state.probed_at, self.config.listing_ttl, now) {
            return Ok(());
        }
        match self.probe_scope(&plan.remote, &mut state) {
            Some(Ok(page)) => {
                measured.probe = true;
                if empty_scope(&page) && state.as_of.is_none() {
                    // As in `sync_scope`, this probe is the whole sync of an
                    // empty, never-synced scope; the run would otherwise
                    // fetch it again. Explain never replaces synced rows.
                    state.probed_at = None;
                    state.run = Some(Scan::new(ScanKind::Full, &state));
                    self.apply_page(&key, &plan.remote, page, &mut state, None, now)?;
                } else {
                    self.store.save_scope_state(&key, &state, now)?;
                }
            }
            Some(Err(error)) => {
                warnings.push(format!("could not measure this scope: {error:#}"));
            }
            None => warnings.push(
                "request budget reached before the size probe; the scope was not measured".into(),
            ),
        }
        Ok(())
    }

    /// `budget` is what the explained run may spend.
    fn explain_within(
        &self,
        program_slug: &str,
        filter: &Filter,
        options: ListingOptions,
        budget: u64,
    ) -> Result<Plan> {
        options.validate()?;
        let snapshot = self.store.read_snapshot()?;
        let slug = program_slug.trim().to_ascii_lowercase();
        let program = self.store.cached_program(&slug)?;
        let program_id = program
            .as_ref()
            .and_then(|cached| cached.data["id"].as_str());
        let program_key = program_id.unwrap_or(&slug);
        let repo_id = self.listing_repo_id(program_key, filter)?;
        let mut plan = self.plan(program_key, repo_id.clone(), filter, options)?;
        let key = scope_key(&plan)?;
        let initial = self.store.scope_state(&key)?.unwrap_or_default();
        let now = Utc::now();
        match plan.mode {
            Mode::ScopedSync => {
                if let Some((pages, issues, basis)) = self.scope_size(&key, &plan, &initial, now)? {
                    plan.estimated_requests = Some(pages);
                    plan.estimated_issues = issues;
                    plan.estimate_basis = Some(basis);
                }
            }
            Mode::Passthrough => options.describe_passthrough(filter, &mut plan),
        }
        plan.all = options.all;
        plan.max_requests = self.config.max_requests;

        // Mirror `list` without requests: which cache would answer, and
        // whether this run would have to fetch listing pages first.
        let (key, state) = self
            .offline_listing(&plan, &initial, options.freshness)?
            .unwrap_or((key, initial));
        plan.cached = Some(state.visible_as_of().is_some());
        // Freshness describes the scope a default run would use, which never
        // falls back to an offline superset and may pick another scope.
        let settled = ListingOptions {
            freshness: Freshness::Default,
            full: false,
            ..options
        };
        let default_plan = self.plan(program_key, repo_id, filter, settled)?;
        let default_key = scope_key(&default_plan)?;
        let default_state = self.store.scope_state(&default_key)?.unwrap_or_default();
        plan.fresh = Some(
            default_state.visible_as_of().is_some()
                && !self.needs_sync(
                    &default_key,
                    &default_plan,
                    &default_state,
                    filter,
                    settled,
                    now,
                )?,
        );
        let online = options.freshness != Freshness::Offline;
        let fetches = online && self.needs_sync(&key, &plan, &state, filter, options, now)?;
        // Mirror `list`: the program record comes first, then `resolve_repo`
        // spends at least one search request on a single `--repo` without a
        // cached UUID when that is affordable.
        let program_request = options.freshness.allows_fetch(
            program.as_ref().map(|cached| cached.fetched_at),
            self.config.program_ttl,
            now,
        );
        let schedule = if filter.applicants_wave.is_some() {
            let cached = self.store.cached_waves(program_key)?;
            Some(u64::from(
                online
                    && (cached
                        .as_ref()
                        .is_some_and(|waves| waves.data.next_page.is_some())
                        || options.freshness.allows_fetch(
                            cached.map(|waves| waves.fetched_at),
                            self.config.waves_ttl,
                            now,
                        )),
            ))
        } else {
            None
        };
        let setup = u64::from(program_request) + schedule.unwrap_or_default();
        let mut remaining = budget.saturating_sub(setup);
        let mut repos = filter.repos.iter();
        let repo_lookup = online
            && repos.next().is_some_and(|first| {
                repos.all(|name| name.eq_ignore_ascii_case(first))
                    && remaining >= REPO_LOOKUP_MIN_BUDGET
            })
            && self
                .store
                .repo_id(program_id.unwrap_or(&slug), &filter.repos[0])?
                .is_none();
        remaining -= u64::from(repo_lookup);
        let mut next_run = NextRun {
            requests: None,
            bound: if repo_lookup {
                Bound::About
            } else {
                Bound::Exact
            },
            program: u64::from(program_request),
            schedule,
            repo_lookup: u64::from(repo_lookup),
            probe: 0,
            pages: Some(0),
            github: None,
        };
        plan.next_sync = Some(match plan.mode {
            _ if !fetches => NextSync::Cached,
            Mode::Passthrough => {
                // Only the pages still missing for the requested window: a
                // resumable listing continues after the rows it holds. A
                // local recheck can drop a row and cost one more page.
                let held = self.passthrough_held(
                    &key,
                    &state,
                    filter,
                    options,
                    now,
                    plan.remote.repo_id.as_deref(),
                )?;
                next_run.pages = plan.estimated_requests.map(|_| {
                    options
                        .target(filter)
                        .saturating_sub(held)
                        .div_ceil(u64::from(PAGE_LIMIT))
                });
                next_run.bound = Bound::About;
                NextSync::Pages
            }
            Mode::ScopedSync => {
                let next = self.next_scope_sync(&plan.remote, &state, options, remaining, now);
                let both = plan.remote.has_pr.is_some()
                    && !state
                        .run
                        .as_ref()
                        .is_some_and(|run| run.pr_pass == plan.remote.has_pr);
                let application_departures = plan.remote.has_applications.is_some()
                    && !state
                        .run
                        .as_ref()
                        .is_some_and(|run| run.applications_pass == plan.remote.has_applications);
                let recent_pages = (
                    Some(1 + u64::from(both) + u64::from(application_departures)),
                    Bound::AtLeast,
                );
                let (pages, bound) = match next {
                    NextSync::Full => {
                        let probe = is_stale(state.probed_at, self.config.listing_ttl, now);
                        next_run.probe = u64::from(probe);
                        remaining = remaining.saturating_sub(u64::from(probe));
                        plan.page_budget = Some(remaining);
                        let bound = match plan.estimate_basis {
                            Some(EstimateBasis::UpperBound) => Bound::AtMost,
                            _ => Bound::About,
                        };
                        (plan.estimated_requests, bound)
                    }
                    NextSync::Resume => match &state.run {
                        Some(run) if run.kind != ScanKind::Incremental => {
                            (resume_pages(&state), Bound::About)
                        }
                        _ => recent_pages,
                    },
                    _ => recent_pages,
                };
                next_run.bound = bound;
                // A probe that finds the scope empty completes the sync;
                // without one, even the last rows take a page request.
                next_run.pages = pages.map(|pages| pages.max(u64::from(next_run.probe == 0)));
                if let Some(pages) =
                    pages.filter(|pages| bound != Bound::AtLeast && *pages > remaining)
                {
                    // `sync_scope` raises the budget of a first full sync, or
                    // of a resumed one, by itself when the caller set no
                    // explicit cap.
                    let mandatory = state.full_at.is_none() || options.full;
                    let used = self.config.max_requests.saturating_sub(remaining);
                    let resumed_full = next == NextSync::Resume
                        && state
                            .run
                            .as_ref()
                            .is_some_and(|run| run.kind != ScanKind::Incremental);
                    plan.auto_max_requests = self
                        .auto_budget(used, pages)
                        .filter(|_| (next == NextSync::Full && mandatory) || resumed_full);
                    // Like the hint in `sync_scope`'s budget error: what
                    // precedes the pages, with a probe, and 5% spare.
                    let before = setup + next_run.repo_lookup + u64::from(next == NextSync::Full);
                    plan.suggested_max_requests = plan
                        .auto_max_requests
                        .is_none()
                        .then(|| (before + pages + pages.div_ceil(20)).next_multiple_of(10));
                }
                next
            }
        });
        match next_run.pages {
            Some(pages) => {
                next_run.requests = Some(setup + next_run.repo_lookup + next_run.probe + pages);
            }
            None => next_run.bound = Bound::Unknown,
        }
        plan.next_run = Some(next_run);
        snapshot.commit()?;
        Ok(plan)
    }

    /// The pages and issue total of a scope's full sync as far as the cache
    /// knows them without a request: from its own probe, from the total a
    /// page listing of the same query recorded, or else bounded by the
    /// smallest total among broader cached scopes.
    fn scope_size(
        &self,
        key: &str,
        plan: &Plan,
        state: &ScopeState,
        now: DateTime<Utc>,
    ) -> Result<Option<(u64, Option<u64>, EstimateBasis)>> {
        if let Some(pages) = state.estimated_requests {
            let basis = if is_stale(state.probed_at, self.config.listing_ttl, now) {
                EstimateBasis::Scope
            } else {
                EstimateBasis::Probe
            };
            return Ok(Some((pages, state.total, basis)));
        }
        let twin = serde_json::to_string(&(Mode::Passthrough, &plan.remote))?;
        let mut size = self
            .store
            .scope_state(&twin)?
            .and_then(|twin| twin.total)
            .map(|total| (total, EstimateBasis::Listing));
        if size.is_none() {
            for (other, cached) in self.store.listing_scopes()? {
                let Some(total) = cached.total.filter(|_| other != key) else {
                    continue;
                };
                let (_, query): (Mode, RemoteQuery) = serde_json::from_str(&other)?;
                if query.covers(&plan.remote) && size.is_none_or(|(least, _)| total < least) {
                    size = Some((total, EstimateBasis::UpperBound));
                }
            }
        }
        Ok(size.map(|(total, basis)| (total.div_ceil(u64::from(PAGE_LIMIT)), Some(total), basis)))
    }

    /// The scan `sync_scope` would start or continue, before its probe.
    fn next_scope_sync(
        &self,
        remote: &RemoteQuery,
        state: &ScopeState,
        options: ListingOptions,
        remaining: u64,
        now: DateTime<Utc>,
    ) -> NextSync {
        if state.run.is_some() && !restarts_incremental(remote, state, options.full) {
            return NextSync::Resume;
        }
        let auto_full = (is_stale(state.full_at, self.config.full_interval, now)
            || state.short.is_some()
            || unverified_pr_filter(remote, state)
            || unverified_applications(remote, state))
            && state
                .estimated_requests
                .is_none_or(|estimate| estimate < remaining);
        if state.full_at.is_none() || options.full || auto_full {
            NextSync::Full
        } else {
            NextSync::Incremental
        }
    }

    pub fn list(
        &mut self,
        program_slug: &str,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<Listing> {
        options.validate()?;
        let program = self.program(program_slug, options.freshness)?;
        self.list_with_program(program_slug, program, filter, options, None)
    }

    /// List issues using the result of [`Self::program`] for this slug.
    /// A caller that just selected a wave can reuse the same program even
    /// on a forced refresh, without spending another request.
    pub fn list_for_program(
        &mut self,
        program_slug: &str,
        program: Refresh<Value>,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<Listing> {
        options.validate()?;
        self.list_with_program(program_slug, program, filter, options, None)
    }

    /// [`Self::list`] with the program record its run already resolved.
    /// A catalogue can also supply a repo ID directly so its rollup joins by
    /// UUID, even when individual issues still have the repository's old name.
    fn list_with_program(
        &mut self,
        program_slug: &str,
        program: Refresh<Value>,
        filter: &Filter,
        options: ListingOptions,
        catalogue_repo: Option<&str>,
    ) -> Result<Listing> {
        if program.data.is_null() {
            return Ok(Listing {
                data: Vec::new(),
                as_of: None,
                partial: true,
                warnings: program.warnings,
                total: 0,
                total_exact: false,
                plan: self.explain(program_slug, filter, options)?,
                held: None,
            });
        }
        let program_id = record_id(&program.data)?;
        // Kept to list again should a stale repository UUID be replaced.
        let resolved_program = Refresh {
            data: program.data.clone(),
            as_of: program.as_of,
            partial: program.partial,
            warnings: Vec::new(),
        };
        // Issues fetched by this call may teach us the UUID mid-scan. The
        // current request still targets the repository scope it started with.
        let (repo_id, resolution) = match catalogue_repo {
            Some(id) => (Some(id.to_owned()), RepoResolution::default()),
            None => {
                let resolution =
                    self.resolve_repo(program_id, program_slug, filter, options.freshness)?;
                (self.listing_repo_id(program_id, filter)?, resolution)
            }
        };
        let now = Utc::now();
        let mut partial = program.partial;
        let mut warnings = program.warnings;
        // Why a single `--repo` is listed program-wide, if it is.
        let fallback = resolution.warnings.first().cloned();
        warnings.extend(resolution.warnings);
        if resolution.unresolved {
            // Without its UUID, only a scan of the whole program could list
            // the repository, which is no answer to a `--repo` question.
            return Ok(Listing {
                data: Vec::new(),
                as_of: None,
                partial: true,
                warnings,
                total: 0,
                total_exact: false,
                plan: self.explain(program_slug, filter, options)?,
                held: None,
            });
        }
        let mut budget_reached = false;

        // On a cache hit, keep the selection and its rows in one snapshot.
        let mut snapshot = self.store.read_snapshot()?;
        let (mut plan, mut key, mut initial) =
            self.listing_plan(program_id, repo_id.clone(), filter, options)?;
        if options.freshness != Freshness::Offline
            && self.needs_sync(&key, &plan, &initial, filter, options, now)?
        {
            snapshot.commit()?;
            let mut lock_busy = false;
            if let Some(_guard) = self.store.lock_scope(&key, SCOPE_LOCK_WAIT)? {
                let mut state = self.store.scope_state(&key)?.unwrap_or_default();
                let changed_while_waiting = state != initial;
                let effective = if changed_while_waiting {
                    ListingOptions {
                        freshness: Freshness::Default,
                        full: false,
                        ..options
                    }
                } else {
                    options
                };
                if self.needs_sync(&key, &plan, &state, filter, effective, now)? {
                    budget_reached = match plan.mode {
                        Mode::Passthrough => {
                            !self.passthrough(&key, &plan.remote, &mut state, filter, effective)?
                        }
                        Mode::ScopedSync => !self
                            .sync_scope(&key, &plan.remote, &mut state, effective, &mut warnings)
                            .map_err(|error| match error.downcast::<ScopeOverBudget>() {
                                Ok(error) => match (resolution.stopped, fallback) {
                                    (Some(stopped), _) => anyhow::anyhow!(stopped),
                                    (None, Some(why)) => anyhow::anyhow!("{why}: {}", error.0),
                                    // Already narrowed to one repository.
                                    (None, None) if single_repo(filter) => {
                                        anyhow::anyhow!(error.0)
                                    }
                                    (None, None) => error.into(),
                                },
                                Err(error) => error,
                            })?,
                    };
                }
            } else {
                lock_busy = true;
            }

            // Work outside the snapshot may advance either the original
            // prefix or a compatible listing. Select the result again.
            snapshot = self.store.read_snapshot()?;
            let (next_plan, next_key, next_state) =
                self.listing_plan(program_id, repo_id.clone(), filter, options)?;
            let completed_since_selection = next_state.as_of.is_some()
                && next_state.run.is_none()
                && (next_key != key
                    || next_state.generation != initial.generation
                    || next_state.as_of != initial.as_of
                    || initial.run.is_some());
            if completed_since_selection {
                budget_reached = false;
            } else if budget_reached {
                partial = true;
                warnings.push(
                    "request budget reached; rerun to continue from the cached cursor".into(),
                );
            } else if lock_busy {
                partial = true;
                warnings
                    .push("another process is syncing this scope; serving cached results".into());
            }
            (plan, key, initial) = (next_plan, next_key, next_state);
        }
        plan.estimated_requests = initial.estimated_requests;
        let alternate = self.offline_listing(&plan, &initial, options.freshness)?;
        let reused_cache = alternate.is_some();
        let (key, state) = alternate.unwrap_or((key, initial));
        let mut matches = self.store.scope_issues(&key, state.visible_generation())?;
        snapshot.commit()?;
        plan.all = options.all;
        plan.max_requests = self.config.max_requests;
        let cached_count = matches.len();
        // Whether a user's single `--repo` scope holds any issue of it.
        let own_rows = matches
            .iter()
            .any(|issue| filter.matches_repo(issue, repo_id.as_deref()));
        matches.retain(|issue| filter.matches(issue, state.pr_verified, now, repo_id.as_deref()));
        let as_of = state.visible_as_of();
        let unverified_pr = as_of.is_some() && !state.pr_verified;
        let unverified_pr = filter.has_pr.filter(|_| unverified_pr);
        let unverified_apps = unverified_applications(&plan.remote, &state);
        if unverified_apps {
            partial = true;
            warnings.push("this older cached listing may include issues that left the application filter; rerun online with --fresh --full to verify".into());
        }
        if let Some(has_pr) = unverified_pr {
            partial = true;
            let (name, effect) = pr_filter_words(has_pr);
            warnings.push(format!("the cached listing cannot confirm Wave's {name} filter{effect}. The next online sync verifies it when a full sync fits the request budget; to verify it now, run this query online with --fresh --full"));
        }
        if options.freshness == Freshness::Offline && is_stale(as_of, self.config.listing_ttl, now)
        {
            warnings.push(if as_of.is_none() {
                "no cached listing for this query".into()
            } else {
                "cached listing is stale".into()
            });
        }
        if reused_cache && state.run.is_some() {
            partial = true;
            warnings.push("only part of a compatible listing is cached".into());
        }
        if options.all {
            // Only a spent budget leaves a cold scope empty; a scope lock held
            // elsewhere already says so with its own warning.
            if as_of.is_none() && budget_reached {
                warnings.push(
                    "no part of this scope is cached yet, so results are empty; rerun with a larger --max-requests".into(),
                );
            } else if as_of.is_some() {
                warnings.extend(Self::unfinished_scope_warning(
                    &state,
                    reused_cache,
                    cached_count,
                ));
            }
        }
        // Whether the served rows miss part of the scope, whatever else made
        // the result partial (a program refresh, a busy lock).
        let unread = as_of.is_none()
            || (reused_cache && state.run.is_some())
            || match plan.mode {
                Mode::ScopedSync => state.run.is_some(),
                Mode::Passthrough => {
                    state.run.is_some() && (matches.len() as u64) < options.target(filter)
                }
            };
        partial |= unread;
        let mut deferred = false;
        let mut total_exact = unverified_pr.is_none() && !unverified_apps;
        if let Some((listed, total)) = state.short {
            partial = true;
            total_exact = false;
            warnings.push(format!(
                "Wave counts {total} issues in this scope but its last full sync listed {listed}; its pages may have shifted during the sync, so results may miss issues; a full sync after listing_ttl retries it when the request budget allows, or rerun with --full"
            ));
        }
        if let Some((listed, total)) = state.short_accepted {
            warnings.push(format!(
                "Wave counts {total} issues in this scope but its last two full syncs both listed only {listed}; Wave's count appears to exceed the issues it serves, so the listing is taken as complete"
            ));
        }

        // A repository-scoped listing without any issue of the repository
        // may come from a UUID Wave no longer uses: recheck it before an
        // empty scope reads as a complete answer.
        if let (None, Some(cached_id), false, false, false) = (
            catalogue_repo,
            plan.remote.repo_id.clone(),
            own_rows,
            unread,
            options.freshness == Freshness::Offline,
        ) {
            let repo = filter.repos[0].clone();
            let recheck = self.recheck_repo_id(program_id, &repo, &cached_id, true)?;
            if recheck.changed {
                let mut listing =
                    self.list_with_program(program_slug, resolved_program, filter, options, None)?;
                listing.warnings.splice(0..0, warnings);
                listing.warnings.push(format!(
                    "the cached Wave UUID of repository {repo} was stale; listed it under its current UUID"
                ));
                return Ok(listing);
            }
            if let Some(warning) = recheck.warning {
                partial = true;
                total_exact = false;
                warnings.push(warning);
            }
            warnings.extend(recheck.note);
        }

        if partial
            && filter.search.is_some()
            && options.freshness == Freshness::Offline
            && !options.all
            && state.run.is_some()
        {
            warnings.push(
                "the cached scan is incomplete; rerun online to continue the title search".into(),
            );
        }

        if plan.mode == Mode::ScopedSync || reused_cache {
            matches.sort_by(|left, right| options.sort.compare(left, right));
        }
        if plan.mode == Mode::ScopedSync {
            if !reused_cache {
                plan.estimated_requests = state.estimated_requests;
            }
        } else {
            options.describe_passthrough(filter, &mut plan);
        }

        let mut held = None;
        let (data, total) = if options.new_since_last {
            if partial {
                warnings.push("discovery was deferred until the scope sync completes".into());
                deferred = true;
                (Vec::new(), 0)
            } else {
                // A learned repo UUID can tighten the remote scope. The
                // discovery baseline still represents the same user filter.
                let name = serde_json::to_string(&(program_id, filter.normalized()))?;
                let ids = matches.iter().map(record_id).collect::<Result<Vec<_>>>()?;
                let page = self.store.discover(
                    &name,
                    &ids,
                    options.offset(),
                    options.limit,
                    options.hold_new,
                    now,
                )?;
                matches.retain(|issue| {
                    issue["id"]
                        .as_str()
                        .is_some_and(|id| page.selected.contains(id))
                });
                let total = page.total;
                held = options.hold_new.then_some(page);
                (matches, total)
            }
        } else {
            let count = matches.len() as u64;
            let total = if plan.mode == Mode::Passthrough
                && filter.search.is_none()
                && !filter.asks_for_availability()
                && !reused_cache
                && state.run.is_some()
            {
                state.total.unwrap_or(count).max(count)
            } else {
                count
            };
            let data = if options.all {
                matches
            } else {
                matches
                    .into_iter()
                    .skip(options.offset())
                    .take(options.limit as usize)
                    .collect()
            };
            (data, total)
        };
        let mut data = data;
        if filter.has_pr == Some(true) {
            let mut hidden = 0;
            for issue in &mut data {
                if has_pr(issue) != Some(true) {
                    issue[WAVE_HAS_PR_FIELD] = true.into();
                    hidden += 1;
                }
            }
            if hidden > 0 {
                warnings.push(format!(
                    "{hidden} listed issue(s) show no PR link, but Wave counts them as having a PR ({WAVE_HAS_PR_FIELD} in JSON); such a PR may be closed or merged; check with --github"
                ));
            }
        }
        Ok(Listing {
            data,
            as_of,
            partial,
            warnings,
            total,
            // Rows that miss part of the scope count a lower bound; so does an
            // unfinished local filter or a deferred discovery.
            total_exact: total_exact
                && !unread
                && !deferred
                && (state.run.is_none()
                    || (filter.search.is_none() && !filter.asks_for_availability())),
            plan,
            held,
        })
    }

    fn offline_listing(
        &self,
        plan: &Plan,
        initial: &ScopeState,
        freshness: Freshness,
    ) -> Result<Option<(String, ScopeState)>> {
        let current_as_of = initial.visible_as_of();
        if freshness != Freshness::Offline
            || (current_as_of.is_some() && (initial.run.is_none() || plan.local.search.is_none()))
        {
            return Ok(None);
        }
        let search = plan.local.search.is_some();
        let catalogue_repo = plan.remote.repo_id.is_some() && plan.local.repos.is_empty();
        let mut complete = Vec::new();
        let mut prefix = None;
        for (key, state) in self.store.listing_scopes()? {
            let Some(as_of) = state.visible_as_of() else {
                continue;
            };
            // An older complete snapshot can predate matches in this prefix.
            if !state.can_supersede(initial) {
                continue;
            }
            let (_, cached): (Mode, RemoteQuery) = serde_json::from_str(&key)?;
            if !cached.covers(&plan.remote)
                || (catalogue_repo && cached.repo_id.is_none() && state.run.is_some())
            {
                continue;
            }
            let observed = if search && state.run.is_some() {
                state.last_page_at.unwrap_or(as_of)
            } else {
                as_of
            };
            let verified = (plan.remote.has_pr.is_none() || state.pr_verified)
                && !unverified_applications(&plan.remote, &state);
            let rank = (verified, observed, std::cmp::Reverse(key));
            if state.run.is_none() {
                complete.push((rank, state));
            } else if prefix.as_ref().is_none_or(|(previous, _)| rank > *previous) {
                prefix = Some((rank, state));
            }
        }
        // The best prefix may itself be a fallback when the requested scope is cold.
        let best = complete
            .into_iter()
            .filter(|(_, state)| {
                !search
                    || prefix
                        .as_ref()
                        .is_none_or(|(_, prefix)| state.can_supersede(prefix))
            })
            .max_by(|left, right| left.0.cmp(&right.0))
            .or(prefix);
        Ok(best.map(|((_, _, std::cmp::Reverse(key)), state)| (key, state)))
    }

    /// Whole-set results from an unfinished scope sync are incomplete; say how
    /// much of the scope they cover. `broader` marks an offline fallback to a
    /// compatible listing, which rerunning offline cannot continue.
    fn unfinished_scope_warning(
        state: &ScopeState,
        broader: bool,
        cached: usize,
    ) -> Option<String> {
        let run = state.run.as_ref()?;
        if !broader && run.kind == ScanKind::Incremental {
            return Some(
                "the incremental refresh of this scope is unfinished, so recent changes may be missing; rerun to continue the sync".into(),
            );
        }
        // A new scan that has fetched no page yet still shows the previous
        // complete generation: stale, but not a fragment.
        if let (false, None, Some(as_of)) = (broader, run.fetched_at, state.as_of) {
            return Some(format!(
                "a full resync of this scope is pending; showing the previous complete sync from {}",
                as_of.to_rfc3339_opts(SecondsFormat::Secs, true)
            ));
        }
        if broader {
            let of_total = state
                .total
                .map_or_else(String::new, |total| format!(" of ~{total}"));
            return Some(format!(
                "results come from a partly cached broader listing ({cached}{of_total} issues); an online run will sync this scope instead"
            ));
        }
        Some(match state.total {
            Some(total) => format!(
                "results cover only the {cached} of ~{total} scope issues cached so far; rerun to continue the sync"
            ),
            None => format!(
                "results cover only the {cached} scope issues cached so far; rerun to continue the sync"
            ),
        })
    }

    /// Settles the given issues held by this listing ([`ListingOptions::hold_new`]).
    /// Issues on other pages and those that stopped matching and matched
    /// again since the listing stay in the queue.
    pub fn acknowledge_new(&mut self, listing: &Listing, ids: &[&str]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        if let Some(page) = &listing.held {
            self.store.acknowledge_discovered(page, ids)?;
        }
        Ok(())
    }

    fn listing_repo_id(&self, program_id: &str, filter: &Filter) -> Result<Option<String>> {
        let mut names = filter.repos.iter().map(|name| name.to_ascii_lowercase());
        let first = names.next();
        match first {
            Some(first) if names.all(|name| name == first) => {
                self.store.repo_id(program_id, &first)
            }
            _ => Ok(None),
        }
    }

    fn listing_plan(
        &self,
        program_id: &str,
        repo_id: Option<String>,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<(Plan, String, ScopeState)> {
        let plan = self.plan(program_id, repo_id, filter, options)?;
        let key = scope_key(&plan)?;
        let state = self.store.scope_state(&key)?.unwrap_or_default();
        Ok((plan, key, state))
    }

    fn plan(
        &self,
        program_id: &str,
        repo_id: Option<String>,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<Plan> {
        let planned = filter.plan(
            program_id.into(),
            repo_id,
            options.sort,
            options.forced_scope(),
        );
        // A repository ID without a user-supplied name filter came from
        // the catalogue. Its ranking can reuse a complete program scan but
        // should sync the repository if the program scan is unfinished.
        let catalogue_repo = planned.remote.repo_id.is_some() && filter.repos.is_empty();
        let current = self.store.scope_state(&scope_key(&planned)?)?;
        if !options.full
            && options.freshness != Freshness::Fresh
            && planned.remote.repo_id.is_some()
        {
            if let Some(exact) = current.as_ref().filter(|s| {
                // A finished program scan may replace a paused catalogue
                // scope, too, if its scan started after the visible pages.
                if s.run.is_some() {
                    catalogue_repo
                } else {
                    s.as_of.is_some()
                }
            }) {
                return self.newer_repo_snapshot(planned, exact, options.freshness);
            }
        }
        // Offline title search compares all compatible caches in offline_listing.
        if options.freshness == Freshness::Offline && filter.search.is_some() {
            return Ok(planned);
        }
        // A paged title search can use a fresh, complete scope even when
        // ordinary pagination has already cached a prefix of the program.
        let search_prefix = planned.mode == Mode::Passthrough
            && filter.search.is_some()
            && options.freshness == Freshness::Default
            && current.as_ref().is_some_and(|state| state.run.is_some());
        if options.full
            || (!search_prefix
                && current
                    .as_ref()
                    .is_some_and(|state| state.run.is_some() || state.as_of.is_some()))
        {
            return Ok(planned);
        }

        // A completed superset is just as authoritative offline and can also
        // preserve a zero-request repeat just after learning a repo UUID.
        let supersets = [
            filter.plan(
                program_id.into(),
                planned.remote.repo_id.clone(),
                options.sort,
                true,
            ),
            filter.plan(program_id.into(), None, options.sort, true),
        ];
        // The unassigned predicate only narrows the download; a warm scope
        // without it still holds every row the local check needs.
        let unassigned_supersets = supersets
            .clone()
            .map(|mut candidate| {
                candidate.remote.assigned_applicant = None;
                candidate
            })
            .into_iter()
            .filter(|_| planned.remote.assigned_applicant.is_some());
        for candidate in supersets.into_iter().chain(unassigned_supersets) {
            if candidate.mode == planned.mode && candidate.remote == planned.remote {
                continue;
            }
            let Some(state) = self.store.scope_state(&scope_key(&candidate)?)? else {
                continue;
            };
            if catalogue_repo && candidate.remote.repo_id.is_none() && state.run.is_some() {
                continue;
            }
            // A partial program scan can cost far more to resume than an
            // available repo scope. A complete snapshot can also predate a
            // match in the current prefix, even within the listing TTL.
            if filter.search.is_some()
                && (state.run.is_some()
                    || current
                        .as_ref()
                        .is_some_and(|prefix| !state.can_supersede(prefix)))
            {
                continue;
            }
            let resuming_repo_scope = !filter.repos.is_empty()
                && candidate.remote.repo_id.is_none()
                && state.run.is_some();
            let usable = resuming_repo_scope
                || state.as_of.is_some_and(|as_of| {
                    !options.freshness.allows_fetch(
                        Some(as_of),
                        self.config.listing_ttl,
                        Utc::now(),
                    )
                });
            if usable {
                // A paged query can also reach an older repository snapshot
                // via its scoped counterpart when its own cache is cold.
                if candidate.remote.repo_id.is_some() && state.run.is_none() {
                    return self.newer_repo_snapshot(candidate, &state, options.freshness);
                }
                return Ok(candidate);
            }
        }
        Ok(planned)
    }

    // Issue rows are shared, but each scope owns its membership. A later
    // program sync can add or drop issues that an exact repo cache still
    // misses or retains. Compare a complete replacement against the exact
    // scope's last observation in the same read snapshot.
    fn newer_repo_snapshot(
        &self,
        mut plan: Plan,
        exact: &ScopeState,
        freshness: Freshness,
    ) -> Result<Plan> {
        let now = Utc::now();
        let mut latest = None;
        let mut replacement = None;
        for (key, state) in self.store.listing_scopes()? {
            if state.run.is_some()
                || state.as_of.is_none()
                || !state.can_supersede(exact)
                || state.first_request_at <= latest
                || freshness.allows_fetch(state.as_of, self.config.listing_ttl, now)
            {
                continue;
            }
            let (mode, remote): (Mode, RemoteQuery) = serde_json::from_str(&key)?;
            if mode == Mode::ScopedSync
                && remote.covers(&plan.remote)
                && (plan.remote.has_pr.is_none() || state.pr_verified)
            {
                latest = state.first_request_at;
                replacement = Some(remote);
            }
        }
        if let Some(remote) = replacement {
            // Keep the predicates we now check locally visible in --explain.
            if remote.state.is_none() {
                plan.local.state = plan.remote.state;
            }
            if remote.has_pr.is_none() {
                plan.local.has_pr = plan.remote.has_pr;
            }
            plan.mode = Mode::ScopedSync;
            plan.remote = remote;
        }
        Ok(plan)
    }

    fn needs_sync(
        &self,
        key: &str,
        plan: &Plan,
        state: &ScopeState,
        filter: &Filter,
        options: ListingOptions,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let is_old =
            options
                .freshness
                .allows_fetch(state.visible_as_of(), self.config.listing_ttl, now);
        Ok(match plan.mode {
            Mode::ScopedSync => options.full || is_old || state.run.is_some(),
            Mode::Passthrough => {
                is_old
                    || (state.run.is_some()
                        && (self
                            .matches(key, state, filter, now, plan.remote.repo_id.as_deref())?
                            .len() as u64)
                            < options.target(filter))
            }
        })
    }

    fn matches(
        &self,
        key: &str,
        state: &ScopeState,
        filter: &Filter,
        now: DateTime<Utc>,
        repo_id: Option<&str>,
    ) -> Result<Vec<Value>> {
        let mut issues = self.store.scope_issues(key, state.visible_generation())?;
        // Only page listings, which always carry the PR predicate, ask.
        issues.retain(|issue| filter.matches(issue, true, now, repo_id));
        Ok(issues)
    }

    /// The page listing a run continues instead of restarting it.
    fn resumable_pass(state: &ScopeState, options: ListingOptions, stale: bool) -> Option<&Scan> {
        state
            .run
            .as_ref()
            .filter(|run| options.freshness != Freshness::Fresh && (!stale || run.paused))
    }

    /// The matching rows a page listing's next run starts from, as
    /// [`Self::passthrough`] decides: those of a scan it resumes, else none.
    fn passthrough_held(
        &self,
        key: &str,
        state: &ScopeState,
        filter: &Filter,
        options: ListingOptions,
        now: DateTime<Utc>,
        repo_id: Option<&str>,
    ) -> Result<u64> {
        let stale =
            options
                .freshness
                .allows_fetch(state.visible_as_of(), self.config.listing_ttl, now);
        let Some(run) = Self::resumable_pass(state, options, stale) else {
            return Ok(0);
        };
        let held: HashSet<String> = self
            .store
            .scope_issues(key, run.generation)?
            .iter()
            .filter(|issue| filter.matches(issue, true, now, repo_id))
            .map(record_id)
            .map(|id| id.map(issue_identity))
            .collect::<Result<_>>()?;
        let held = held.len() as u64;
        // A stale scan that already holds the window restarts.
        Ok(if stale && held >= options.target(filter) {
            0
        } else {
            held
        })
    }

    fn passthrough(
        &mut self,
        key: &str,
        remote: &RemoteQuery,
        state: &mut ScopeState,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<bool> {
        let now = Utc::now();
        let stale =
            options
                .freshness
                .allows_fetch(state.visible_as_of(), self.config.listing_ttl, now);
        let target = options.target(filter);
        let add_matches = |ids: &mut HashSet<String>, rows: Vec<Value>| -> Result<()> {
            for issue in rows
                .iter()
                .filter(|issue| filter.matches(issue, true, now, remote.repo_id.as_deref()))
            {
                ids.insert(issue_identity(record_id(issue)?));
            }
            Ok(())
        };
        let mut data_version = self.store.data_version()?;
        let mut matched = HashSet::new();
        let restart = if let Some(run) = Self::resumable_pass(state, options, stale) {
            add_matches(&mut matched, self.store.scope_issues(key, run.generation)?)?;
            // Resume a budget-limited search across TTL expiry only if it needs more rows.
            stale && matched.len() as u64 >= target
        } else {
            true
        };
        let mut previous = None;
        if restart {
            let scan = Scan::new(ScanKind::Pass, state);
            previous = state.run.replace(scan).map(|old| (old, state.total));
            state.total = None;
            matched.clear();
        }
        let generation = state.run.as_ref().expect("passthrough scan").generation;
        while (matched.len() as u64) < target {
            let run = state.run.as_mut().expect("passthrough scan");
            let q = RemoteQuery {
                limit: options.passthrough_limit(
                    filter,
                    matched.len() as u64,
                    run.cursor.is_some(),
                ),
                ..remote.clone()
            };
            let request_started_at = Utc::now();
            let Some(result) = self.request(|source| source.issues_page(&q, run.cursor.as_deref()))
            else {
                // Retain the visible prefix if a refresh could not fetch even its first page.
                if let Some((old, total)) = previous {
                    state.run = Some(old);
                    state.total = total;
                }
                if let Some(run) = &mut state.run {
                    run.paused = true;
                }
                self.store.save_scope_state(key, state, Utc::now())?;
                return Ok(false);
            };
            let page = result?;
            run.paused = false;
            let touched = self.apply_page(key, remote, page, state, None, request_started_at)?;
            if state.run.is_none() {
                return Ok(true);
            }
            previous = None;
            let current_version = self.store.data_version()?;
            let rows = if current_version == data_version {
                for id in &touched {
                    matched.remove(&issue_identity(id));
                }
                // Repeated rows can be older than the stored issue or change its title.
                self.store.scope_issues_by_id(key, generation, &touched)?
            } else {
                // Other connections can refresh shared issues while this scope is locked.
                data_version = current_version;
                matched.clear();
                self.store.scope_issues(key, generation)?
            };
            add_matches(&mut matched, rows)?;
        }
        Ok(true)
    }

    fn sync_scope(
        &mut self,
        key: &str,
        remote: &RemoteQuery,
        state: &mut ScopeState,
        options: ListingOptions,
        warnings: &mut Vec<String>,
    ) -> Result<bool> {
        let now = Utc::now();
        if state.run.is_none() || restarts_incremental(remote, state, options.full) {
            let mandatory_full = state.full_at.is_none() || options.full;
            // A full sync that ended short is retried, and an unverified PR
            // filter verified, whenever it fits.
            let auto_full = (is_stale(state.full_at, self.config.full_interval, now)
                || state.short.is_some()
                || unverified_pr_filter(remote, state)
                || unverified_applications(remote, state))
                && state
                    .estimated_requests
                    .is_none_or(|estimate| estimate < self.remaining());
            let mut kind = ScanKind::Incremental;
            if mandatory_full || auto_full {
                // The probe only sizes the scan. One that `--explain` or a
                // run the budget stopped has stored, and no scan has used, is
                // not repeated while it is as current as a cached listing.
                let probed = if is_stale(state.probed_at, self.config.listing_ttl, now) {
                    let Some(result) = self.probe_scope(remote, state) else {
                        return Ok(false);
                    };
                    Some(result?)
                } else {
                    None
                };
                if let Some(estimate) = state.estimated_requests.filter(|_| mandatory_full) {
                    self.raise_budget(estimate, "this scope's full sync", warnings);
                }
                let remaining = self.remaining();
                match state.estimated_requests {
                    Some(estimate) if estimate > remaining && mandatory_full => {
                        self.store.save_scope_state(key, state, now)?;
                        // Leave room for a probe again in case the rerun
                        // comes after the stored one has expired.
                        let before = self.config.max_requests.saturating_sub(remaining)
                            + u64::from(probed.is_none());
                        let suggested =
                            (before + estimate + estimate.div_ceil(20)).next_multiple_of(10);
                        let after = if probed.is_some() {
                            " after the probe"
                        } else {
                            ""
                        };
                        return Err(ScopeOverBudget(format!(
                            "scope needs about {estimate} page requests{after}, with {remaining} remaining; rerun once with --max-requests {suggested} (later runs sync incrementally)"
                        ))
                        .into());
                    }
                    Some(estimate) if estimate > remaining => {}
                    _ => {
                        kind = ScanKind::Full;
                        // A later full sync measures the scope again.
                        state.probed_at = None;
                    }
                }
                if let Some(page) =
                    probed.filter(|page| kind == ScanKind::Full && empty_scope(page))
                {
                    state.run = Some(Scan::new(kind, state));
                    self.apply_page(key, remote, page, state, None, now)?;
                    return Ok(true);
                }
            }
            state.run = Some(Scan::new(kind, state));
            self.store.save_scope_state(key, state, now)?;
        } else if let Some(pages) = resume_pages(state) {
            // An interrupted full sync resumes within the same bounds.
            self.raise_budget(pages, "the rest of this scope's full sync", warnings);
        }

        let cutoff = state.high_water.and_then(|watermark| {
            TimeDelta::from_std(self.config.overlap)
                .ok()
                .and_then(|overlap| watermark.checked_sub_signed(overlap))
        });
        // Open and assigned status can be rechecked locally. Wave can return
        // prLink=null even for hasPr=true, so a scope with a PR predicate needs
        // both partitions of the same update window. Never reuse a legacy broad
        // cursor for a partition.
        if state.run.as_ref().is_some_and(|run| {
            run.kind == ScanKind::Incremental
                && ((remote.has_pr.is_some() && run.pr_pass.is_none())
                    || (remote.has_applications.is_some() && run.applications_pass.is_none()))
        }) {
            let mut scan = Scan::new(ScanKind::Incremental, state);
            scan.pr_pass = remote.has_pr.map(|v| !v);
            scan.applications_pass = remote.has_applications.map(|v| !v);
            state.run = Some(scan);
        }
        let mut incremental = RemoteQuery {
            state: None,
            has_pr: None,
            assigned_applicant: None,
            ..remote.clone()
        };
        while let Some(run) = &state.run {
            let query = if run.kind == ScanKind::Incremental {
                incremental.has_applications = run.applications_pass;
                incremental.has_pr = if run.applications_pass == remote.has_applications {
                    run.pr_pass
                } else {
                    None
                };
                &incremental
            } else {
                remote
            };
            let request_started_at = Utc::now();
            let Some(result) =
                self.request(|source| source.issues_page(query, run.cursor.as_deref()))
            else {
                return Ok(false);
            };
            self.apply_page(key, remote, result?, state, cutoff, request_started_at)?;
        }
        Ok(true)
    }

    /// Send the `limit=1` request that sizes a scope before its full sync and
    /// record the result in `state`. `None` when the budget is spent.
    fn probe_scope(
        &mut self,
        remote: &RemoteQuery,
        state: &mut ScopeState,
    ) -> Option<Result<Page<Value>>> {
        let probe = RemoteQuery {
            limit: 1,
            ..remote.clone()
        };
        let result = self.request(|source| source.issues_page(&probe, None))?;
        if let Ok(page) = &result {
            state.total = page.total;
            state.estimated_requests = page
                .total
                .map(|total| total.div_ceil(u64::from(PAGE_LIMIT)));
            state.probed_at = Some(Utc::now());
        }
        Some(result)
    }

    fn apply_page(
        &mut self,
        key: &str,
        remote: &RemoteQuery,
        mut page: Page<Value>,
        state: &mut ScopeState,
        cutoff: Option<DateTime<Utc>>,
        request_started_at: DateTime<Utc>,
    ) -> Result<HashSet<String>> {
        let now = Utc::now();
        let run = state.run.as_mut().context("missing scope scan")?;
        let end_of_overlap = run.kind == ScanKind::Incremental
            && cutoff.is_some_and(|cutoff| {
                !page.data.is_empty()
                    && page.data.iter().all(|issue| {
                        issue_time(issue, "updatedAt").is_some_and(|updated| updated < cutoff)
                    })
            });
        if end_of_overlap {
            page.data.clear();
        }
        let (kept, dropped): (Vec<Value>, Vec<Value>) = std::mem::take(&mut page.data)
            .into_iter()
            .partition(|issue| {
                issue["waveProgramId"]
                    .as_str()
                    .is_none_or(|program| program == remote.program_id)
            });
        page.data = kept;
        // Counted by distinct ID, as the scope's own rows are.
        run.dropped_ids.extend(
            dropped
                .iter()
                .filter_map(|issue| record_id(issue).ok().map(issue_identity)),
        );
        let newest = page
            .data
            .iter()
            .filter_map(|issue| issue_time(issue, "updatedAt"))
            .max();
        run.high_water = run.high_water.max(newest);
        if run.fetched_at.is_none() && run.kind != ScanKind::Incremental {
            state.first_request_at = Some(request_started_at);
        }
        state.last_page_at = Some(now);
        run.fetched_at.get_or_insert(now);
        let generation = run.generation;
        let position = run.position;
        let next = page.next_cursor.filter(|_| !end_of_overlap);
        if let Some(next) = &next {
            if run.cursor.as_ref() == Some(next) || !run.seen_cursors.insert(next.clone()) {
                bail!("Wave returned a repeated cursor for this scope");
            }
        }
        let app_departure =
            run.applications_pass.is_some() && run.applications_pass != remote.has_applications;
        if app_departure || (run.pr_pass.is_some() && run.pr_pass != remote.has_pr) {
            if next.is_none() {
                if app_departure {
                    run.applications_pass = remote.has_applications;
                } else {
                    run.pr_pass = remote.has_pr;
                }
                run.seen_cursors.clear();
            }
            run.cursor = next;
            self.store
                .commit_departures(key, &remote.program_id, &page.data, state, now)?;
            return Ok(HashSet::new());
        }
        // An incremental scan reads a broader query, whose count is not the scope's.
        if run.kind != ScanKind::Incremental {
            state.pr_verified = remote.has_pr.is_some();
            state.total = page.total.or(state.total);
        }
        if next.is_none() {
            if run.kind != ScanKind::Incremental {
                // A scan that ends short of Wave's count missed issues,
                // perhaps because its pages shifted during the scan. Rows
                // of other programs count, as Wave's count includes them.
                let short = match state.total {
                    Some(total) => {
                        let ids = page
                            .data
                            .iter()
                            .map(record_id)
                            .collect::<Result<Vec<_>>>()?;
                        let listed = self.store.scope_member_count(key, generation, &ids)?
                            + run.dropped_ids.len() as u64;
                        (listed < total).then_some((listed, total))
                    }
                    None => None,
                };
                // Short by as many issues as the short scan before it, the
                // scan is taken as all Wave serves, so that a count Wave
                // never meets neither defers discovery nor forces a full
                // sync after every TTL.
                let shortfall = |(listed, total): (u64, u64)| total - listed;
                let repeated = short
                    .zip(state.short.or(state.short_accepted))
                    .is_some_and(|(now, before)| shortfall(now) == shortfall(before));
                (state.short, state.short_accepted) = if repeated {
                    (None, short)
                } else {
                    (short, None)
                };
            }
            if remote.has_applications.is_some()
                && (run.kind == ScanKind::Full || state.full_at == state.as_of)
            {
                state.applications_verified = true;
            }
            state.generation = generation;
            state.as_of = if run.kind == ScanKind::Pass {
                run.fetched_at
            } else {
                Some(now)
            };
            if run.kind == ScanKind::Full {
                state.full_at = Some(now);
                state.high_water = run.high_water;
            } else if run.kind == ScanKind::Incremental {
                state.high_water = state.high_water.max(run.high_water);
            }
            state.run = None;
        } else {
            run.cursor = next;
            run.position += page.data.len() as i64;
        }
        self.store.commit_page(
            key,
            &remote.program_id,
            &page.data,
            (generation, position),
            state,
            now,
        )
    }

    /// The budget a run may raise itself to so that `pages` page requests
    /// fit after the `used` ones, with 5% spare for retries; `None` without
    /// an automatic ceiling, or when that would exceed it.
    fn auto_budget(&self, used: u64, pages: u64) -> Option<u64> {
        let ceiling = self.config.auto_max_requests?;
        let needed = (used + pages + pages.div_ceil(20)).next_multiple_of(10);
        (needed > self.config.max_requests && needed <= ceiling).then_some(needed)
    }

    /// Raise the budget by itself, up to the automatic ceiling, so that
    /// `pages` page requests fit, and say so in `warnings`. The ceiling bounds
    /// the source's own cap too, which outlives this engine; nothing changes
    /// when the pages fit already, or when they would not fit below it.
    fn raise_budget(&mut self, pages: u64, what: &str, warnings: &mut Vec<String>) {
        let remaining = self.remaining();
        if pages <= remaining {
            return;
        }
        let used = self.config.max_requests.saturating_sub(remaining);
        let (Some(raised), Some(ceiling)) =
            (self.auto_budget(used, pages), self.config.auto_max_requests)
        else {
            return;
        };
        let default = self.config.max_requests;
        if self.source.extend_budget(raised - default, ceiling) {
            self.config.max_requests = raised;
            warnings.push(format!(
                "{what} needs about {pages} page requests, more than the {remaining} left in the request budget of {default}; raised it to {raised} for this run (pass --max-requests to cap it)"
            ));
        }
    }

    fn remaining(&self) -> u64 {
        self.config
            .max_requests
            .saturating_sub(self.calls)
            .min(self.source.remaining_requests().unwrap_or(u64::MAX))
    }

    fn request<T>(&mut self, run: impl FnOnce(&S) -> Result<T>) -> Option<Result<T>> {
        if self.remaining() == 0 {
            return None;
        }
        self.calls += 1;
        match run(self.source) {
            Err(error) if error.downcast_ref::<BudgetExhausted>().is_some() => None,
            result => Some(result),
        }
    }
}

/// Where the evidence that Wave has no `repo#number` in a program is kept.
/// Version 1 (`wave-absent:`) records were also saved when Wave's fuzzy
/// repository search missed a repository that is in the program, so they
/// are never read.
/// The record of a recheck of `repo`'s cached UUID that could not confirm it.
fn recheck_key(program_id: &str, repo: &str) -> String {
    format!("repo-recheck-v1:{program_id}:{}", repo.to_ascii_lowercase())
}

fn absence_key(program_id: &str, repo: &str, number: u64) -> String {
    format!(
        "wave-absent-v2:{program_id}:{}#{number}",
        repo.to_ascii_lowercase()
    )
}

/// A program repository's identity across upstream pages.
fn repo_identity(record: &Value) -> Option<String> {
    [&record["repo"]["id"], &record["id"]]
        .into_iter()
        .find_map(|id| id.as_str().filter(|id| !id.is_empty()))
        .map(str::to_owned)
}

fn lookup_refresh(data: Option<Value>, program: Refresh<Value>) -> Refresh<Option<Value>> {
    Refresh {
        data,
        as_of: Some(Utc::now()),
        partial: program.partial,
        warnings: program.warnings,
    }
}

/// The page requests left in an interrupted full or other non-incremental
/// sync of the scope, when its size is known.
fn resume_pages(state: &ScopeState) -> Option<u64> {
    let run = state
        .run
        .as_ref()
        .filter(|run| run.kind != ScanKind::Incremental)?;
    let fetched = run.position.max(0) as u64;
    state.total.map(|total| {
        total
            .saturating_sub(fetched)
            .div_ceil(u64::from(PAGE_LIMIT))
    })
}

/// A probe that found nothing is already the complete scan of its scope.
fn empty_scope(page: &Page<Value>) -> bool {
    page.total == Some(0) && page.data.is_empty() && page.next_cursor.is_none()
}

/// The name of a `--has-pr` or `--no-pr` filter, and what a listing that
/// cannot confirm it may get wrong.
fn pr_filter_words(has_pr: bool) -> (&'static str, &'static str) {
    if has_pr {
        (
            "has-PR",
            " and may omit issues that Wave counts without showing a PR link",
        )
    } else {
        ("no-PR", "")
    }
}

/// Whether a synced listing with a PR predicate predates the record of Wave's
/// own classification: a no-PR one may hold issues Wave counts as having a
/// PR, a has-PR one issues that lost theirs. Only a full sync settles it.
fn unverified_pr_filter(remote: &RemoteQuery, state: &ScopeState) -> bool {
    remote.has_pr.is_some() && state.as_of.is_some() && !state.pr_verified
}

// A legacy full sync is complete. Legacy incremental scans after that
// could not observe departures older than the next overlap window.
fn unverified_applications(remote: &RemoteQuery, state: &ScopeState) -> bool {
    remote.has_applications.is_some()
        && !state.applications_verified
        && state.full_at.is_some()
        && state.full_at != state.as_of
}

/// Whether a scan that is not continued makes way for a new one: a full
/// refresh restarts an incremental scan, and one from before the PR
/// partitions has a cursor for neither of them.
fn restarts_incremental(remote: &RemoteQuery, state: &ScopeState, full: bool) -> bool {
    state.run.as_ref().is_some_and(|run| {
        run.kind == ScanKind::Incremental
            && (full || (run.pr_pass.is_none() && unverified_pr_filter(remote, state)))
    })
}

fn scope_key(plan: &Plan) -> Result<String> {
    let key = serde_json::to_string(&(plan.mode, &plan.remote))?;
    Ok(key)
}

fn cached_value<T>(
    cached: Option<Cached<T>>,
    missing: T,
    budget: bool,
    resource: &str,
    ttl: Duration,
    now: DateTime<Utc>,
) -> Refresh<T> {
    let mut warnings = Vec::new();
    if budget {
        warnings.push(format!(
            "request budget reached before refreshing {resource}"
        ));
    }
    let partial = budget || cached.is_none();
    if let Some(cached) = cached {
        if is_stale(Some(cached.fetched_at), ttl, now) {
            warnings.push(format!("cached {resource} is stale"));
        }
        Refresh {
            data: cached.data,
            as_of: Some(cached.fetched_at),
            partial,
            warnings,
        }
    } else {
        warnings.push(format!("no cached {resource} data"));
        Refresh {
            data: missing,
            as_of: None,
            partial,
            warnings,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueReference {
    Id(String),
    GitHub(String, u64),
}

impl IssueReference {
    pub fn parse(reference: &str) -> Result<Self> {
        let reference = reference.trim();
        if is_uuid(reference) {
            return Ok(Self::Id(reference.to_ascii_lowercase()));
        }
        let repo_number = [
            "https://github.com/",
            "http://github.com/",
            "https://www.github.com/",
        ]
        .iter()
        .find_map(|prefix| reference.strip_prefix(prefix))
        .and_then(|path| path.split(['?', '#']).next())
        .map(|path| path.trim_end_matches('/'))
        .and_then(|path| path.rsplit_once("/issues/"))
        .or_else(|| reference.rsplit_once('#'));
        if let Some((repo, number)) = repo_number {
            if let Some((owner, name)) = repo.split_once('/') {
                if valid_repo_part(owner) && valid_repo_part(name) {
                    if let Ok(number) = number.parse::<u64>() {
                        if number > 0 {
                            return Ok(Self::GitHub(repo.to_owned(), number));
                        }
                    }
                }
            }
        }
        bail!("issue reference must be a Wave UUID, owner/repo#number, or GitHub issue URL")
    }
}

/// The identity used to count and compare rows while preserving their wire JSON.
pub(crate) fn issue_identity(id: &str) -> String {
    if is_uuid(id) {
        id.to_ascii_lowercase()
    } else {
        id.to_owned()
    }
}

pub(crate) fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn valid_repo_part(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod repo_progress_tests {
    use super::*;
    use crate::store::TempDb;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::json;
    use std::cell::RefCell;

    /// Wave with the second catalogue page only; records requested pages.
    struct Source(RefCell<Vec<u32>>);

    impl WaveSource for Source {
        fn program(&self, _: &str) -> Result<Value> {
            bail!("the program record is cached")
        }

        fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
            bail!("no waves endpoint")
        }

        fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> Result<Page<Value>> {
            bail!("no issue listing")
        }

        fn issue(&self, _: &str) -> Result<Option<Value>> {
            bail!("no single-issue endpoint")
        }

        fn program_repos(&self, _: &str, query: &RepoQuery) -> Result<Page<Value>> {
            self.0.borrow_mut().push(query.page);
            Ok(Page {
                data: vec![repo("other/repo")],
                total: Some(2),
                next_cursor: None,
            })
        }
    }

    fn repo(name: &str) -> Value {
        json!({ "id": format!("program-repo-{name}"), "issueCount": 1, "repo": { "gitHubRepoFullName": name } })
    }

    fn names(listing: &RepoListing) -> Vec<&str> {
        listing
            .data
            .iter()
            .filter_map(|record| record["repo"]["gitHubRepoFullName"].as_str())
            .collect()
    }

    fn catalogue_key(kind: &str) -> Result<String> {
        Ok(serde_json::to_string(&(
            kind,
            "program",
            None::<String>,
            Vec::<String>::new(),
        ))?)
    }

    /// Two connections to a cache with only the first page of refresh 1.
    fn in_progress(db: &TempDb, now: DateTime<Utc>) -> Result<(Store, Store)> {
        let reader = Store::open(db.path())?;
        let writer = Store::open(db.path())?;
        reader.save_program("stellar", &json!({"id": "program"}), now)?;
        let progress = RepoCatalogue {
            data: vec![repo("first/repo")],
            total: Some(2),
            pages: 1,
            generation: 1,
            ..RepoCatalogue::default()
        };
        reader.save_repo_progress(&catalogue_key("unfinished-catalogue")?, &progress, now)?;
        Ok((reader, writer))
    }

    fn finish_refresh(writer: &Store, generation: u64, now: DateTime<Utc>) -> Result<()> {
        let mut other = repo("other/repo");
        other["issueCount"] = json!(2);
        let complete = RepoCatalogue {
            data: vec![repo("first/repo"), other],
            total: Some(2),
            pages: 2,
            generation,
            ..RepoCatalogue::default()
        };
        writer.publish_repo_catalogue(
            &catalogue_key("catalogue")?,
            &catalogue_key("unfinished-catalogue")?,
            generation,
            complete,
            now,
        )?;
        Ok(())
    }

    #[test]
    fn offline_reader_keeps_the_prefix_when_a_catalogue_is_published_between_reads() -> Result<()> {
        let db = TempDb::new("repo-refresh")?;
        let (mut reader, writer) = in_progress(&db, Utc::now())?;
        let mut reads = 0;
        reader.conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name: "repo_listings",
                column_name: "raw_json",
            } = ctx.action
            {
                reads += 1;
                if reads == 2 {
                    // The first SELECT saw no complete catalogue. Remove
                    // the prefix just before the second SELECT reads it.
                    finish_refresh(&writer, 1, Utc::now()).unwrap();
                }
            }
            Authorization::Allow
        }))?;
        let options = RepoOptions {
            freshness: Freshness::Offline,
            ..RepoOptions::default()
        };
        let source = Source(RefCell::default());
        let mut engine = Engine::new(&mut reader, &source, EngineConfig::default());
        let prefix = engine.ranked_repos("stellar", &options)?;
        assert_eq!(names(&prefix), ["first/repo"]);
        assert!(prefix.partial && !prefix.total_exact);
        let complete = engine.ranked_repos("stellar", &options)?;
        assert_eq!(names(&complete), ["other/repo", "first/repo"]);
        assert!(!complete.partial && complete.total_exact);
        Ok(())
    }

    #[test]
    fn a_slow_refresh_pages_over_the_newer_catalogue_that_won_publication() -> Result<()> {
        // The other process can resume the very same checkpoint, with
        // the same start time, or start a separate refresh.
        for generation in [1, 2] {
            check_publication(generation)?;
        }
        Ok(())
    }

    fn check_publication(generation: u64) -> Result<()> {
        let db = TempDb::new("repo-refresh")?;
        let published = Utc::now();
        let started = published - TimeDelta::seconds(generation as i64 - 1);
        let (mut reader, writer) = in_progress(&db, started)?;
        // Publish just before the reader executes its conditional write.
        reader.conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Insert {
                table_name: "repo_listings",
            } = ctx.action
            {
                finish_refresh(&writer, generation, published).unwrap();
            }
            Authorization::Allow
        }))?;
        let source = Source(RefCell::default());
        let mut engine = Engine::new(&mut reader, &source, EngineConfig::default());
        let mut options = RepoOptions {
            limit: 1,
            ..RepoOptions::default()
        };
        // The two refreshes disagree on which repository ranks first.
        let first = engine.ranked_repos("stellar", &options)?;
        options.page = 2;
        let second = engine.ranked_repos("stellar", &options)?;
        assert_eq!(*source.0.borrow(), [2]);
        assert_eq!(names(&first), ["other/repo"], "generation {generation}");
        assert_eq!(names(&second), ["first/repo"]);
        assert_eq!(first.as_of, second.as_of);
        assert_eq!(
            first.as_of.unwrap().timestamp_millis(),
            published.timestamp_millis()
        );
        Ok(())
    }

    /// A complete catalogue of refresh 1 and the progress of refresh
    /// `generation`, all written in the same millisecond, as a fast run or a
    /// clock that steps back produces.
    fn tied_rows(generation: u64) -> Result<(Store, String)> {
        let store = Store::memory()?;
        let now = Utc::now();
        store.save_program("stellar", &json!({ "id": "program" }), now)?;
        let complete = RepoCatalogue {
            data: vec![repo("old/repo")],
            total: Some(1),
            pages: 1,
            generation: 1,
            ..RepoCatalogue::default()
        };
        let progress_key = catalogue_key("unfinished-catalogue")?;
        store.publish_repo_catalogue(
            &catalogue_key("catalogue")?,
            &progress_key,
            complete.generation,
            complete,
            now,
        )?;
        let progress = RepoCatalogue {
            data: vec![repo("new/repo")],
            total: Some(2),
            pages: 1,
            generation,
            ..RepoCatalogue::default()
        };
        store.save_repo_progress(&progress_key, &progress, now)?;
        Ok((store, progress_key))
    }

    #[test]
    fn repos_reads_and_refreshes_a_cached_wave_page_by_program_id() -> Result<()> {
        let mut store = Store::memory()?;
        // Pin the original cache key and payload independently of today's serializers.
        let key = r#"["program",{"search":"repo","languages":["rust"],"sort":"issues","limit":1,"page":2}]"#;
        let old = json!({"data": [repo("old/repo")], "total": 3, "has_next": true});
        store.save_repo_listing(key, &old, Utc::now())?;
        let source = Source(RefCell::default());
        let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
        let query = RepoQuery {
            search: Some(" repo ".into()),
            languages: vec!["Rust".into(), " rust ".into()],
            sort: Some(RepoSort::Issues),
            limit: 1,
            page: 2,
        };
        let cached: Refresh<RepoPage> = engine.repos("program", &query, Freshness::Default)?;
        assert_eq!(serde_json::to_value(cached.data)?, old);
        assert!(!cached.partial);
        let fresh = engine.repos("program", &query, Freshness::Fresh)?;
        assert_eq!(fresh.data.data, [repo("other/repo")]);
        assert!(!fresh.data.has_next);
        let offline = engine.repos("program", &query, Freshness::Offline)?;
        assert_eq!(offline.data.data, fresh.data.data);
        assert_eq!(offline.data.total, Some(2));
        assert_eq!(*source.0.borrow(), [2]);
        Ok(())
    }

    #[test]
    fn a_catalogue_shorter_than_waves_count_is_never_exact() -> Result<()> {
        let mut store = Store::memory()?;
        let now = Utc::now();
        store.save_program("stellar", &json!({ "id": "program" }), now)?;
        // An earlier build stored two repositories against Wave's count of
        // three as complete; a refresh then runs out of budget at once.
        let short = RepoCatalogue {
            data: vec![repo("a/repo"), repo("b/repo")],
            total: Some(3),
            pages: 1,
            ..RepoCatalogue::default()
        };
        store.publish_repo_catalogue(
            &catalogue_key("catalogue")?,
            &catalogue_key("unfinished-catalogue")?,
            short.generation,
            short,
            now,
        )?;
        let source = Source(RefCell::default());
        let config = EngineConfig {
            max_requests: 0,
            ..EngineConfig::default()
        };
        let listing = Engine::new(&mut store, &source, config).ranked_repos(
            "stellar",
            &RepoOptions {
                freshness: Freshness::Fresh,
                ..RepoOptions::default()
            },
        )?;
        assert_eq!(names(&listing), ["a/repo", "b/repo"]);
        assert!(listing.partial);
        assert!(!listing.total_exact);
        Ok(())
    }

    #[test]
    fn a_later_refresh_continues_whatever_the_clock_says() -> Result<()> {
        let (mut store, progress_key) = tied_rows(2)?;
        let source = Source(RefCell::default());
        let listing = Engine::new(&mut store, &source, EngineConfig::default())
            .ranked_repos("stellar", &RepoOptions::default())?;
        assert_eq!(*source.0.borrow(), [2]);
        assert_eq!(names(&listing), ["new/repo", "other/repo"]);
        assert!(
            !listing.partial && listing.total_exact,
            "{:?}",
            listing.warnings
        );
        // Finishing it cleared its own progress and replaced the catalogue.
        assert!(store.cached_repo_listing::<Value>(&progress_key)?.is_none());
        let complete: Option<Cached<RepoCatalogue>> =
            store.cached_repo_listing(&catalogue_key("catalogue")?)?;
        assert_eq!(complete.map(|complete| complete.data.generation), Some(2));
        Ok(())
    }

    #[test]
    fn progress_of_an_earlier_refresh_never_displaces_the_catalogue() -> Result<()> {
        // The same refresh, or one from an earlier build without a
        // generation: the complete catalogue is at least as new.
        for generation in [1, 0] {
            let (mut store, progress_key) = tied_rows(generation)?;
            let source = Source(RefCell::default());
            let listing = Engine::new(&mut store, &source, EngineConfig::default())
                .ranked_repos("stellar", &RepoOptions::default())?;
            assert!(source.0.borrow().is_empty());
            assert_eq!(names(&listing), ["old/repo"]);
            assert!(!listing.partial);
            assert!(store.cached_repo_listing::<Value>(&progress_key)?.is_some());
        }
        Ok(())
    }

    #[test]
    fn a_new_refresh_orders_after_every_stored_one() -> Result<()> {
        let (mut store, progress_key) = tied_rows(5)?;
        let counter = catalogue_key("catalogue-generation")?;
        let rows = [catalogue_key("catalogue")?, progress_key];
        let next = |store: &mut Store| {
            store.next_repo_generation(&counter, [&rows[0], &rows[1]], Utc::now())
        };
        assert_eq!(next(&mut store)?, 6);
        assert_eq!(next(&mut store)?, 7);
        // A pruned counter still orders after the stored rows.
        store
            .conn
            .execute("DELETE FROM repo_listings WHERE key = ?1", [&counter])?;
        assert_eq!(next(&mut store)?, 6);
        Ok(())
    }
}

#[cfg(test)]
mod listing_snapshot_tests {
    use super::*;
    use crate::gateway::Gateway;
    use crate::source::HttpWaveSource;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
    use serde_json::json;
    use std::sync::Arc;

    fn snapshot_fixture() -> Result<(Store, Store, Filter, HttpWaveSource)> {
        let path = std::env::current_exe()?
            .with_file_name(format!("listing-refresh-{}.db", rand::random::<u64>()));
        let reader = Store::open(&path)?;
        reader.save_program("stellar", &json!({"id":"program"}), Utc::now())?;
        let filter = Filter {
            search: Some("needle".into()),
            ..Filter::default()
        };
        let source = HttpWaveSource::new(Arc::new(Gateway::new(0, Default::default())?));
        Ok((reader, Store::open(path)?, filter, source))
    }

    #[test]
    fn legacy_no_pr_membership_is_unverified_until_a_full_refresh() -> Result<()> {
        let (mut reader, mut writer, _, source) = snapshot_fixture()?;
        let filter = available_filter();
        let key = scope_key(&filter.plan("program".into(), None, Sort::Updated, true))?;
        let now = Utc::now();
        let legacy = ScopeState {
            generation: 1,
            as_of: Some(now),
            full_at: Some(now),
            high_water: Some(now),
            ..ScopeState::default()
        };
        let row = json!({"id":"hidden","state":"open","assignedApplicant":null,
                         "prLink":null,"updatedAt":"2020-01-01T00:00:00Z"});
        writer.commit_page(&key, "program", &[row], (1, 0), &legacy, now)?;
        let mut engine = Engine::new(&mut reader, &source, EngineConfig::default());
        for freshness in [Freshness::Default, Freshness::Offline] {
            let listing = engine.list(
                "stellar",
                &filter,
                ListingOptions {
                    freshness,
                    all: true,
                    ..ListingOptions::default()
                },
            )?;
            assert!(listing.partial && !listing.total_exact);
            assert!(listing
                .warnings
                .iter()
                .any(|w| w.contains("--fresh --full")));
        }
        Ok(())
    }

    #[test]
    fn cached_title_search_keeps_its_snapshot_when_a_full_refresh_starts() -> Result<()> {
        let (mut reader, mut writer, filter, source) = snapshot_fixture()?;
        let broad = scope_key(&filter.plan("program".into(), None, Sort::Updated, true))?;
        let now = Utc::now();
        let mut state = ScopeState {
            generation: 1,
            as_of: Some(now),
            ..ScopeState::default()
        };
        let row = json!({"id":"match","title":"needle","state":"open"});
        writer.commit_page(
            &broad,
            "program",
            std::slice::from_ref(&row),
            (1, 0),
            &state,
            now,
        )?;
        let writer_key = broad.clone();
        let mut reads = 0;
        reader.conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "sync_state",
                    column_name: "state_json"
                }
            ) {
                reads += 1;
                if reads == 3 {
                    state.run = Some(Scan::new(ScanKind::Full, &state));
                    writer.save_scope_state(&writer_key, &state, now).unwrap();
                }
            }
            Authorization::Allow
        }))?;
        let result = Engine::new(&mut reader, &source, EngineConfig::default()).list(
            "stellar",
            &filter,
            ListingOptions::default(),
        )?;
        assert!(reader.scope_state(&broad)?.unwrap().run.is_some());
        assert_eq!(result.data, [row]);
        assert_eq!(result.total, 1);
        assert!(result.total_exact && !result.partial);
        Ok(())
    }

    #[test]
    fn completed_title_search_drops_obsolete_budget_and_lock_warnings() -> Result<()> {
        for (lock_busy, stale_program) in [(false, false), (true, false), (false, true)] {
            let (mut reader, mut writer, filter, source) = snapshot_fixture()?;
            let key = scope_key(&filter.plan("program".into(), None, Sort::Updated, true))?;
            let mut guard = if lock_busy {
                writer.lock_scope(&key, Duration::ZERO)?
            } else {
                None
            };
            assert_eq!(guard.is_some(), lock_busy);
            let row = json!({"id":"finished","title":"needle","state":"open"});
            let fetched = row.clone();
            let mut begins = 0;
            reader.conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                if matches!(
                    ctx.action,
                    AuthAction::Transaction {
                        operation: TransactionOperation::Begin
                    }
                ) {
                    begins += 1;
                    if begins == 2 {
                        let now = Utc::now();
                        let state = ScopeState {
                            generation: 1,
                            as_of: Some(now),
                            ..ScopeState::default()
                        };
                        writer
                            .commit_page(
                                &key,
                                "program",
                                std::slice::from_ref(&fetched),
                                (1, 0),
                                &state,
                                now,
                            )
                            .unwrap();
                        drop(guard.take());
                    }
                }
                Authorization::Allow
            }))?;
            let options = ListingOptions {
                sync: true,
                ..ListingOptions::default()
            };
            let mut config = EngineConfig::default();
            if stale_program {
                config.program_ttl = Duration::ZERO;
            }
            let result =
                Engine::new(&mut reader, &source, config).list("stellar", &filter, options)?;
            assert_eq!(result.data, [row]);
            assert_eq!(result.partial, stale_program, "{:?}", result.warnings);
            // A complete scope counts every match, whatever the program
            // refresh did.
            assert!(result.total_exact);
            if stale_program {
                assert!(result
                    .warnings
                    .iter()
                    .any(|message| message.contains("before refreshing program")));
                assert!(result
                    .warnings
                    .iter()
                    .all(|message| message.contains("program")));
            } else {
                assert!(result.warnings.is_empty(), "{:?}", result.warnings);
            }
        }
        Ok(())
    }

    #[test]
    fn title_search_compares_the_prefix_and_completed_scope_in_one_snapshot() -> Result<()> {
        let (mut reader, mut writer, filter, source) = snapshot_fixture()?;
        let now = Utc::now();
        let key = |forced| scope_key(&filter.plan("program".into(), None, Sort::Updated, forced));
        let prefix_key = key(false)?;
        let broad_key = key(true)?;
        let mut prefix = ScopeState::default();
        let mut run = Scan::new(ScanKind::Pass, &prefix);
        run.fetched_at = Some(now);
        prefix.run = Some(run);
        prefix.last_page_at = Some(now);
        let row = |id: &str| json!({"id":id, "title":"needle", "state":"open"});
        writer.commit_page(
            &prefix_key,
            "program",
            &[row("old-a"), row("old-b")],
            (1, 0),
            &prefix,
            now,
        )?;

        // Commit both changes after plan reads the prefix, just before it looks
        // up the broad scope. Its scan started before the newest prefix row.
        let start = now + TimeDelta::milliseconds(1);
        let observed = start + TimeDelta::milliseconds(1);
        let mut state_reads = 0;
        reader.conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name: "sync_state",
                column_name: "state_json",
            } = ctx.action
            {
                state_reads += 1;
                if state_reads == 2 {
                    prefix.last_page_at = Some(observed);
                    writer
                        .commit_page(
                            &prefix_key,
                            "program",
                            &[row("new")],
                            (1, 2),
                            &prefix,
                            observed,
                        )
                        .unwrap();
                    let broad = ScopeState {
                        generation: 1,
                        first_request_at: Some(start),
                        as_of: Some(observed),
                        ..ScopeState::default()
                    };
                    writer
                        .commit_page(&broad_key, "program", &[], (1, 0), &broad, observed)
                        .unwrap();
                }
            }
            Authorization::Allow
        }))?;
        let listing = Engine::new(&mut reader, &source, EngineConfig::default()).list(
            "stellar",
            &filter,
            ListingOptions {
                limit: 1,
                ..ListingOptions::default()
            },
        )?;
        assert!(
            reader.scope_state(&key(true)?)?.is_some(),
            "the broad scan committed"
        );
        assert_eq!(listing.plan.mode, Mode::Passthrough);
        assert_eq!(listing.total, 2);
        assert!(!listing.total_exact);
        Ok(())
    }
}
