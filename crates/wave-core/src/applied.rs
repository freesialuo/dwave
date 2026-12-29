//! The issues a GitHub user applied to through Drips Wave.
//!
//! When someone applies to a Wave issue, Drips posts a comment from the
//! applicant's own GitHub account on the issue, containing
//! [`APPLIED_PHRASE`]. The public Wave API exposes no applications, so
//! GitHub is the only record of them. [`AppliedClient::applications`] finds
//! them with one GitHub search (`commenter:LOGIN "…" in:comments is:issue`,
//! 100 results per request), and [`AppliedClient::comments`] confirms an
//! issue by reading its comments: one GraphQL request per
//! [`COMMENT_BATCH`] issues with a token, or one REST request per issue
//! without one. Reading comments both dates an application and catches one
//! that GitHub search has not indexed yet (search lags new comments by a
//! few minutes); it also rules out issues where the user only commented
//! while someone else applied.
//!
//! Everything is read-only and drawn from the [`Gateway`] request budget.
//! Results are cached in the GitHub cache table under `applied:` keys.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use reqwest::{header, Url};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::applications::{applicant, Comment};
use crate::config::parse_duration;
use crate::engine::Freshness;
use crate::gateway::{BudgetExhausted, Gateway, GetRequest, GraphQlRequest, HttpStatus};
use crate::github::github_token;
use crate::store::Store;

mod changes;
mod slots;
pub(crate) use changes::valid_baseline;
pub use changes::{ApplicationChanges, ChangeScan};
pub use slots::{
    applicant_login, cancelled, owner, slot, summarize_slots, Owner, Slot, SlotSummary,
};

/// The text of the comment Drips posts from the applicant's account.
pub use crate::applications::APPLICATION_PHRASE as APPLIED_PHRASE;
/// Drips assigns at most this many issues per organization to one
/// contributor in one wave.
pub const ORG_ASSIGNED_LIMIT: u64 = 4;
/// Drips accepts at most this many pending applications per contributor.
pub const PENDING_LIMIT: u64 = 15;
/// Issues whose comments one GraphQL request reads.
pub const COMMENT_BATCH: usize = 100;
/// Comments read per issue: one GraphQL connection or one REST page.
const COMMENTS_PER_PAGE: u32 = 100;
/// REST pages of comments read per issue before giving up on it.
pub const REST_COMMENT_PAGES: usize = 3;
/// GitHub search returns at most 1,000 results: 10 pages of 100.
const SEARCH_PAGES: usize = 10;
const HOST: &str = "api.github.com";
/// The last login seen; each token's own is kept under
/// `applied:viewer:FINGERPRINT` (see [`token_fingerprint`]).
const VIEWER_KEY: &str = "applied:viewer";
const UNAUTHENTICATED: &str =
    "GitHub is unauthenticated (60 requests/hour, 10 searches/minute); set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to read the comments of 100 issues per request";
const BUDGET: &str =
    "request budget reached before every application was read; rerun to continue (comment checks already read stay cached), or raise --max-requests";

/// One issue the user applied to, as GitHub search reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Application {
    /// `owner/name` as GitHub reports it now.
    pub repo: String,
    pub number: u64,
    pub title: String,
    /// GitHub's state: `open` or `closed`.
    pub state: String,
    /// GitHub assignees' logins.
    pub assignees: Vec<String>,
    pub url: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    /// When the application comment was posted, once its comments are read.
    #[serde(default)]
    pub applied_at: Option<DateTime<Utc>>,
}

impl Application {
    fn key(&self) -> String {
        format!("{}#{}", self.repo.to_ascii_lowercase(), self.number)
    }

    /// The organization or user that owns the repository.
    pub fn org(&self) -> &str {
        self.repo
            .split_once('/')
            .map_or(&self.repo, |(owner, _)| owner)
    }

    /// Whether `login` is among the GitHub assignees.
    pub fn assigned_to(&self, login: &str) -> bool {
        self.assignees
            .iter()
            .any(|assignee| assignee.eq_ignore_ascii_case(login))
    }
}

/// Where an application stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationStatus {
    /// The user is assigned, on GitHub or on Wave. Counts toward the
    /// per-organization limit, whatever the issue's state.
    Assigned,
    /// The issue is open and not assigned to the user, including one that
    /// GitHub shows as assigned to somebody else. Use [`slot`] for occupancy.
    Pending,
    /// The issue is closed and was not assigned to the user.
    Closed,
}

/// The status of `application` for `login`. `wave_assignee` is the login
/// Wave shows as assigned, when the Wave issue is cached.
pub fn status(
    application: &Application,
    login: &str,
    wave_assignee: Option<&str>,
) -> ApplicationStatus {
    if application.assigned_to(login)
        || wave_assignee.is_some_and(|assignee| assignee.eq_ignore_ascii_case(login))
    {
        ApplicationStatus::Assigned
    } else if application.state.eq_ignore_ascii_case("open") {
        ApplicationStatus::Pending
    } else {
        ApplicationStatus::Closed
    }
}

/// Applications per organization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OrgCount {
    pub org: String,
    pub applications: u64,
    pub pending: u64,
    pub assigned: u64,
    pub closed: u64,
}

/// Counts of applications against the Drips limits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub login: String,
    pub applications: u64,
    pub pending: u64,
    pub assigned: u64,
    pub closed: u64,
    pub pending_limit: u64,
    pub org_assigned_limit: u64,
    /// Most applications first, then by name.
    pub orgs: Vec<OrgCount>,
}

/// Counts `(organization, status)` pairs per organization and overall.
pub fn summarize<'a>(
    login: &str,
    rows: impl IntoIterator<Item = (&'a str, ApplicationStatus)>,
) -> Summary {
    let mut summary = Summary {
        login: login.to_owned(),
        pending_limit: PENDING_LIMIT,
        org_assigned_limit: ORG_ASSIGNED_LIMIT,
        ..Summary::default()
    };
    let mut orgs: BTreeMap<String, OrgCount> = BTreeMap::new();
    for (org, status) in rows {
        let count = orgs
            .entry(org.to_ascii_lowercase())
            .or_insert_with(|| OrgCount {
                org: org.to_owned(),
                ..OrgCount::default()
            });
        count.applications += 1;
        summary.applications += 1;
        let (total, own) = match status {
            ApplicationStatus::Assigned => (&mut summary.assigned, &mut count.assigned),
            ApplicationStatus::Pending => (&mut summary.pending, &mut count.pending),
            ApplicationStatus::Closed => (&mut summary.closed, &mut count.closed),
        };
        *total += 1;
        *own += 1;
    }
    summary.orgs = orgs.into_values().collect();
    summary.orgs.sort_by(|left, right| {
        right.applications.cmp(&left.applications).then_with(|| {
            left.org
                .to_ascii_lowercase()
                .cmp(&right.org.to_ascii_lowercase())
        })
    });
    summary
}

/// Legacy status-based warnings. Use [`SlotSummary::warnings`] for slot estimates.
/// The per-organization
/// limit applies within one wave, so it is checked only when `per_wave`
/// says the summary covers a single wave's window.
pub fn limit_warnings(summary: &Summary, per_wave: bool) -> Vec<String> {
    let mut warnings = Vec::new();
    let pending = summary.pending;
    if pending > PENDING_LIMIT {
        warnings.push(format!(
            "{pending} pending applications (open issues not assigned to you) exceed the Drips limit of {PENDING_LIMIT}; Drips may refuse new applications until some are resolved"
        ));
    } else if pending == PENDING_LIMIT {
        warnings.push(format!(
            "{pending} pending applications (open issues not assigned to you) reach the Drips limit of {PENDING_LIMIT}; Drips may refuse new applications until some are resolved"
        ));
    }
    for org in summary.orgs.iter().filter(|_| per_wave) {
        let name = &org.org;
        let assigned = org.assigned;
        if assigned > ORG_ASSIGNED_LIMIT {
            warnings.push(format!(
                "{name}: {assigned} issues assigned to you exceed the Drips limit of {ORG_ASSIGNED_LIMIT} per organization per wave"
            ));
        } else if assigned == ORG_ASSIGNED_LIMIT {
            warnings.push(format!(
                "{name}: {assigned} issues assigned to you reach the Drips limit of {ORG_ASSIGNED_LIMIT} per organization per wave"
            ));
        } else if assigned + org.pending > ORG_ASSIGNED_LIMIT {
            warnings.push(format!(
                "{name}: {assigned} assigned and {} pending applications, but Drips assigns at most {ORG_ASSIGNED_LIMIT} issues per organization per wave, so at most {} more can be assigned",
                org.pending,
                ORG_ASSIGNED_LIMIT - assigned
            ));
        }
    }
    warnings
}

/// A time span applications are counted in, such as one wave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Window {
    pub since: DateTime<Utc>,
    /// Exclusive; `None` is open-ended.
    pub until: Option<DateTime<Utc>>,
}

impl Window {
    fn includes(self, at: DateTime<Utc>) -> bool {
        at >= self.since && self.until.is_none_or(|until| at < until)
    }

    /// Whether the application falls in the window: `None` when that is
    /// unknown, because its comment was not read. An issue last updated
    /// before the window cannot have been applied to in it, since the
    /// comment itself would have updated it.
    pub fn contains(&self, application: &Application) -> Option<bool> {
        match application.applied_at {
            Some(at) => Some(self.includes(at)),
            None if application
                .updated_at
                .is_some_and(|updated| updated < self.since) =>
            {
                Some(false)
            }
            None => None,
        }
    }
}

/// `--since`: a duration before `now` (`7d`), a date (`2026-12-01`, UTC
/// midnight), or an RFC 3339 time.
pub fn parse_since(raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    if let Ok(duration) = parse_duration(raw) {
        let delta = chrono::TimeDelta::from_std(duration).ok();
        return delta
            .and_then(|delta| now.checked_sub_signed(delta))
            .with_context(|| format!("--since {raw:?} is outside the supported calendar"));
    }
    if let Ok(time) = DateTime::parse_from_rfc3339(raw) {
        return Ok(time.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists")
            .and_utc());
    }
    bail!("invalid --since {raw:?}; use a duration such as 7d, a date such as 2026-12-01, or an RFC 3339 time")
}

/// A GitHub login: letters, digits and single inner hyphens, at most 39
/// characters. Checked before it is put in a search query.
pub fn validate_login(login: &str) -> Result<()> {
    ensure!(
        !login.is_empty()
            && login.len() <= 39
            && !login.starts_with('-')
            && !login.ends_with('-')
            && login
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "invalid GitHub login {login:?}"
    );
    Ok(())
}

/// The applications GitHub search found for a user.
#[derive(Clone, Debug, Default)]
pub struct AppliedList {
    pub login: String,
    /// In the order GitHub returned them, without duplicates.
    pub applications: Vec<Application>,
    /// When the search was made; `None` when nothing is known.
    pub as_of: Option<DateTime<Utc>>,
    /// Every page of the search was read.
    pub complete: bool,
    pub partial: bool,
    pub warnings: Vec<String>,
    verified_assignees: BTreeSet<String>,
}

impl AppliedList {
    /// Older searches cannot distinguish a missing array from an empty one.
    pub fn assignees_verified(&self, app: &Application) -> bool {
        self.verified_assignees.contains(&app.key())
    }

    pub fn contains(&self, repo: &str, number: u64) -> bool {
        self.applications
            .iter()
            .any(|app| app.number == number && app.repo.eq_ignore_ascii_case(repo))
    }
}

/// What reading an issue's comments showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentCheck {
    /// The user posted the application comment at this time.
    Applied(DateTime<Utc>),
    /// Every comment was read, and none is the user's application; or
    /// GitHub has no such issue.
    NotApplied,
    /// Not known: the comments could not be read this time (see the
    /// warnings), or there are more than were read.
    Unknown,
}

/// Application dates observed for one login on an issue. A partial page may
/// confirm a match, but cannot rule out a later application.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct CommentDates {
    pub(crate) dates: Vec<DateTime<Utc>>,
    pub(crate) complete: bool,
}

impl CommentDates {
    pub(crate) fn from_cache(body: &Value) -> Result<Self> {
        let first = Option::<DateTime<Utc>>::deserialize(
            body.get("applied_at")
                .context("missing applied_at in cached comment check")?,
        )?;
        if body.get("dates").is_some() {
            let history = Self::deserialize(body)?;
            ensure!(
                history.dates.iter().min() == first.as_ref(),
                "inconsistent application dates in cached comment check"
            );
            return Ok(history);
        }
        // Legacy positives only recorded the first date. Legacy negatives
        // were written only after the last page.
        Ok(Self {
            dates: first.into_iter().collect(),
            complete: first.is_none(),
        })
    }

    fn check(&self, window: Option<Window>) -> CommentCheck {
        match self
            .dates
            .iter()
            .filter(|at| window.is_none_or(|w| w.includes(**at)))
            .min()
        {
            Some(&at) => CommentCheck::Applied(at),
            None if self.complete => CommentCheck::NotApplied,
            None => CommentCheck::Unknown,
        }
    }

    fn save(&self, store: &Store, key: &str, now: DateTime<Utc>) -> Result<()> {
        let mut body = serde_json::to_value(self)?;
        // Other consumers and older clients still read the first date.
        body["applied_at"] = json!(self.dates.iter().min());
        write_row(store, key, &body, now)
    }
}

/// The comment checks of a list of issues, in the same order.
#[derive(Clone, Debug, Default)]
pub struct CommentBatch {
    pub results: Vec<CommentCheck>,
    /// Some check is unknown because a request failed, the budget ran out,
    /// or an offline run had nothing cached.
    pub partial: bool,
    pub warnings: Vec<String>,
}

/// What a run would spend on finding applications, for `--explain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SearchCost {
    /// `GET /user` to learn the login of the token.
    pub identity: u64,
    /// Search pages; `None` when the cache gives no size.
    pub search: Option<u64>,
    /// The cached search is fresh.
    pub cached: bool,
    pub authenticated: bool,
    /// The login to look for is known without a token: given, or cached.
    pub login_known: bool,
}

/// Reads applications from GitHub, within the gateway's request budget.
pub struct AppliedClient {
    gateway: Arc<Gateway>,
    ttl: Duration,
    token: OnceLock<Option<String>>,
    /// Why no more requests are sent in this run.
    halted: OnceLock<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CachedSearch {
    login: String,
    applications: Vec<Application>,
    complete: bool,
    /// GitHub returned incomplete results, or more than search shows, so
    /// some applications may be missing even though no page is left.
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    verified_assignees: BTreeSet<String>,
}

struct CachedRow {
    body: Value,
    fetched_at: DateTime<Utc>,
}

/// What the cache knows of the current credential's login.
enum Viewer {
    /// Cached for this token, or the last login when there is no token.
    Match(CachedRow),
    /// Cached without a fingerprint, so its credential is unknown.
    Legacy(CachedRow),
    /// Only another token's login is cached.
    Other,
    None,
}

impl AppliedClient {
    /// `ttl` is how long a search, the token's login, and a comment read
    /// that found no application stay fresh. A found application stays
    /// cached until `--fresh` or `cache prune`.
    pub fn new(gateway: Arc<Gateway>, ttl: Duration) -> Self {
        Self {
            gateway,
            ttl,
            token: OnceLock::new(),
            halted: OnceLock::new(),
        }
    }

    /// A client with the token given by the caller instead of taken from the
    /// environment or `gh`; `None` reads without one.
    pub fn with_token(gateway: Arc<Gateway>, ttl: Duration, token: Option<String>) -> Self {
        let client = Self::new(gateway, ttl);
        client
            .token
            .set(token)
            .expect("a new client has no token yet");
        client
    }

    fn token(&self) -> Option<&str> {
        self.token.get_or_init(github_token).as_deref()
    }

    pub fn authenticated(&self) -> bool {
        self.token().is_some()
    }

    /// Whether a cached comment read made at `as_of` that found no
    /// application still holds: within the TTL, and not under `--fresh`.
    /// A found application holds until `--fresh` or `cache prune`.
    pub fn trusts_negative(
        &self,
        as_of: DateTime<Utc>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> bool {
        freshness != Freshness::Fresh
            && !Freshness::Default.allows_fetch(Some(as_of), self.ttl, now)
    }

    /// The login cached for the current credential, if any, however old.
    pub fn cached_login(&self, store: &Store) -> Result<Option<String>> {
        Ok(match self.viewer(store)? {
            Viewer::Match(row) | Viewer::Legacy(row) => viewer_login(&row),
            Viewer::Other | Viewer::None => None,
        })
    }

    /// The cached login of the current credential. With a token, the entry
    /// kept under its fingerprint; failing that, the last login cached,
    /// which is either another credential's ([`Viewer::Other`]) or one
    /// cached before fingerprints were recorded ([`Viewer::Legacy`]).
    /// Without a token, the last login cached, whoever it belongs to.
    fn viewer(&self, store: &Store) -> Result<Viewer> {
        let last = read_row(store, VIEWER_KEY)?.filter(|row| viewer_login(row).is_some());
        let Some(token) = self.token() else {
            return Ok(last.map_or(Viewer::None, Viewer::Match));
        };
        let fingerprint = token_fingerprint(token);
        if let Some(row) =
            read_row(store, &viewer_key(&fingerprint))?.filter(|row| viewer_login(row).is_some())
        {
            return Ok(Viewer::Match(row));
        }
        Ok(match last {
            None => Viewer::None,
            Some(row) => match row.body["token"].as_str() {
                Some(known) if known != fingerprint => Viewer::Other,
                Some(_) => Viewer::Match(row),
                None => Viewer::Legacy(row),
            },
        })
    }

    /// The GitHub login to look for: `user` when given, else the token's
    /// login (`GET /user`, cached for the TTL under a fingerprint of the
    /// token, so a switch of account is noticed at once). Offline, the
    /// login cached for this token; one cached for another token is an
    /// error, and without any token the last login cached serves. Without
    /// either there is nobody to look for, which is an error; it suggests
    /// `--user LOGIN` only when `user_option` says the command has that
    /// option.
    pub fn login(
        &self,
        store: &Store,
        user: Option<&str>,
        user_option: bool,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<String> {
        if let Some(user) = user {
            validate_login(user)?;
            return Ok(user.to_owned());
        }
        let viewer = self.viewer(store)?;
        let (cached_login, as_of) = match &viewer {
            Viewer::Match(row) | Viewer::Legacy(row) => (viewer_login(row), Some(row.fetched_at)),
            Viewer::Other | Viewer::None => (None, None),
        };
        // A login cached before fingerprints were recorded cannot be tied
        // to this token: it is checked again online, and used offline.
        let unverified = matches!(viewer, Viewer::Legacy(_)) && self.token().is_some();
        let refresh =
            cached_login.is_none() || unverified || freshness.allows_fetch(as_of, self.ttl, now);
        if !refresh || freshness == Freshness::Offline {
            if matches!(viewer, Viewer::Other) {
                bail!(
                    "the cached GitHub login belongs to another GitHub token than the current one; {}",
                    if user_option {
                        "run once online to learn this token's login, or pass --user LOGIN"
                    } else {
                        "run once online to learn this token's login"
                    }
                );
            }
            return cached_login.with_context(|| {
                if user_option {
                    "no GitHub login is cached for offline use; pass --user LOGIN, or run once online with a GitHub token"
                } else {
                    "no GitHub login is cached for offline use; run once online with a GitHub token"
                }
            });
        }
        let Some(token) = self.token() else {
            return cached_login.with_context(|| {
                if user_option {
                    "finding your applications needs your GitHub login: set GITHUB_TOKEN or GH_TOKEN, run `gh auth login`, or pass --user LOGIN"
                } else {
                    "finding your applications needs your GitHub login: set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`"
                }
            });
        };
        let mut request = GetRequest::new(format!("https://{HOST}/user"));
        request.bearer_token = Some(token.to_owned());
        request.accept = Some("application/vnd.github+json".into());
        let login = match self.gateway.get_json::<Value>(request) {
            Ok(response) => response
                .body
                .and_then(|body| body["login"].as_str().map(str::to_owned))
                .filter(|login| validate_login(login).is_ok()),
            Err(error) => {
                if let Some(login) = cached_login {
                    return Ok(login);
                }
                return Err(error).context(halt_reason_text("reading the token's GitHub login"));
            }
        };
        let login = login.context("GitHub did not return a login for the token")?;
        write_viewer(store, &login, Some(token), now)?;
        Ok(login)
    }

    /// The issues GitHub search shows `login` applied to, from the cache
    /// within the TTL. Failures become warnings, with any cached list.
    pub fn applications(
        &self,
        store: &Store,
        login: &str,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<AppliedList> {
        validate_login(login)?;
        let key = search_key(login);
        let cached = read_search(store, &key)?;
        let as_of = cached.as_ref().map(|(_, at)| *at);
        let mut list = AppliedList {
            login: login.to_owned(),
            ..AppliedList::default()
        };
        if let Some((search, at)) = &cached {
            list.applications.clone_from(&search.applications);
            list.verified_assignees
                .clone_from(&search.verified_assignees);
            list.complete = search.complete && !search.truncated;
            list.as_of = Some(*at);
            if !search.complete {
                list.partial = true;
                list.warnings
                    .push("the cached search for applications was not finished; rerun online to complete it".into());
            } else if search.truncated {
                list.partial = true;
                list.warnings.push(
                    "the cached search for applications returned incomplete results; some applications may be missing until a later search".into(),
                );
            }
        }
        if !freshness.allows_fetch(as_of, self.ttl, now) {
            match as_of {
                None => {
                    list.partial = true;
                    list.warnings.push(format!(
                        "no cached applications for {login} in offline mode; run `dwave applied` online first"
                    ));
                }
                Some(at) if Freshness::Default.allows_fetch(Some(at), self.ttl, now) => {
                    list.warnings.push(format!(
                        "using stale GitHub cache of applications from {}",
                        at.to_rfc3339_opts(SecondsFormat::Secs, true)
                    ));
                }
                Some(_) => {}
            }
            return Ok(list);
        }
        if !self.authenticated() {
            list.warnings.push(UNAUTHENTICATED.into());
        }
        let mut found: Vec<Application> = Vec::new();
        let mut verified_assignees = BTreeSet::new();
        let mut next = Some(search_url(login)?);
        let mut pages = 0;
        let mut complete = false;
        let mut truncated = false;
        let mut total = 0;
        let mut failure = None;
        while let Some(url) = next.take() {
            if pages == SEARCH_PAGES {
                list.warnings.push(format!(
                    "GitHub search returns at most {} results; older applications are not listed",
                    SEARCH_PAGES * 100
                ));
                complete = true;
                truncated = true;
                break;
            }
            pages += 1;
            let mut request = GetRequest::new(url.as_str());
            request.bearer_token = self.token().map(str::to_owned);
            request.accept = Some("application/vnd.github+json".into());
            let response = match self.gateway.get_json::<Value>(request) {
                Ok(response) => response,
                Err(error) => {
                    failure = Some(if error.downcast_ref::<BudgetExhausted>().is_some() {
                        BUDGET.to_owned()
                    } else if let Some(HttpStatus { status: 422, .. }) = error.downcast_ref() {
                        format!("GitHub search rejected the query for {login} (HTTP 422); check that the GitHub user exists")
                    } else {
                        format!(
                            "GitHub search for applications failed: {}",
                            halt_reason(&error)
                        )
                    });
                    break;
                }
            };
            let Some(body) = response.body else {
                failure = Some("GitHub search returned no content".into());
                break;
            };
            let Some(items) = body["items"].as_array() else {
                failure = Some("GitHub search returned unexpected content".into());
                break;
            };
            if body["incomplete_results"] == true {
                list.partial = true;
                truncated = true;
                list.warnings.push(
                    "GitHub search timed out and returned incomplete results; rerun later".into(),
                );
            }
            total = total.max(body["total_count"].as_u64().unwrap_or(0));
            for raw in items {
                let Some(item) = parse_search_item(raw) else {
                    continue;
                };
                if let Some(known) = found.iter().find(|known| {
                    known.number == item.number && known.repo.eq_ignore_ascii_case(&item.repo)
                }) {
                    if known.assignees != item.assignees
                        || known.state != item.state
                        || !assignees_verified(raw)
                    {
                        verified_assignees.remove(&item.key());
                    }
                } else {
                    if assignees_verified(raw) {
                        verified_assignees.insert(item.key());
                    }
                    found.push(item);
                }
            }
            next = next_url(&response.headers);
            if next.is_none() {
                complete = true;
            }
        }
        if let Some(failure) = failure {
            list.partial = true;
            list.verified_assignees.clear();
            list.warnings.push(failure);
            // Keep the cached list, and add what this run found.
            for item in found {
                if let Some(known) = list.applications.iter_mut().find(|known| {
                    known.number == item.number && known.repo.eq_ignore_ascii_case(&item.repo)
                }) {
                    *known = item;
                } else {
                    list.applications.push(item);
                }
            }
            return Ok(list);
        }
        // Search can omit the next link or repeat issues across pages.
        // A last page by itself does not establish complete coverage.
        if total > found.len() as u64 {
            truncated = true;
            list.warnings.push(format!(
                "GitHub search counted {total} issues but returned only {} distinct issues; some applications may be missing",
                found.len()
            ));
        }
        let search = CachedSearch {
            login: login.to_owned(),
            applications: found,
            verified_assignees,
            complete,
            truncated,
        };
        write_row(store, &key, &serde_json::to_value(&search)?, now)?;
        list.applications = search.applications;
        list.verified_assignees = search.verified_assignees;
        list.complete = complete && !truncated;
        list.as_of = Some(now);
        list.partial = truncated;
        list.warnings
            .retain(|warning| !warning.starts_with("the cached search"));
        Ok(list)
    }

    /// What [`Self::applications`] would spend now, from the cache alone.
    pub fn search_cost(
        &self,
        store: &Store,
        user: Option<&str>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<SearchCost> {
        let authenticated = self.authenticated();
        let viewer = self.viewer(store)?;
        let (known, as_of) = match &viewer {
            Viewer::Match(row) | Viewer::Legacy(row) => (viewer_login(row), Some(row.fetched_at)),
            Viewer::Other | Viewer::None => (None, None),
        };
        let login = user.map(str::to_owned).or(known);
        let identity = u64::from(
            user.is_none()
                && authenticated
                && (matches!(viewer, Viewer::Legacy(_))
                    || freshness.allows_fetch(as_of, self.ttl, now))
                && freshness != Freshness::Offline,
        );
        let cached = match &login {
            Some(login) => read_search(store, &search_key(login))?,
            None => None,
        };
        let fresh = cached.as_ref().is_some_and(|(search, at)| {
            search.complete && !freshness.allows_fetch(Some(*at), self.ttl, now)
        });
        let search = if freshness == Freshness::Offline || fresh {
            Some(0)
        } else {
            cached
                .as_ref()
                .map(|(search, _)| (search.applications.len() as u64).div_ceil(100).max(1))
        };
        Ok(SearchCost {
            identity,
            search,
            cached: fresh,
            authenticated,
            login_known: login.is_some(),
        })
    }

    /// Whether the user's application comment is among each issue's
    /// comments. A found application is cached until `--fresh`; a read that
    /// found none stays fresh for the TTL. With a token this reads
    /// [`COMMENT_BATCH`] issues per GraphQL request; without one, one REST
    /// request per issue. It stops when the budget runs out or GitHub
    /// refuses, leaving the rest [`CommentCheck::Unknown`].
    pub fn comments(
        &self,
        store: &Store,
        login: &str,
        issues: &[(String, u64)],
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<CommentBatch> {
        self.comments_in_window(store, login, issues, freshness, now, None)
    }

    /// Return the first observed matching date within the requested window.
    pub fn comments_in_window(
        &self,
        store: &Store,
        login: &str,
        issues: &[(String, u64)],
        freshness: Freshness,
        now: DateTime<Utc>,
        window: Option<Window>,
    ) -> Result<CommentBatch> {
        validate_login(login)?;
        let mut batch = CommentBatch {
            results: vec![CommentCheck::Unknown; issues.len()],
            ..CommentBatch::default()
        };
        let mut queue: Vec<(usize, String, u64)> = Vec::new();
        let mut offline_missing = 0;
        let mut offline_stale = 0;
        for (index, (repo, number)) in issues.iter().enumerate() {
            let Ok(key) = comment_key(login, repo, *number) else {
                batch.results[index] = CommentCheck::NotApplied;
                continue;
            };
            if freshness != Freshness::Fresh {
                let cached = read_row(store, &key)?;
                let (answer, stale_negative) = self.cached_application(
                    store,
                    login,
                    (repo, *number),
                    cached.as_ref(),
                    window,
                    now,
                )?;
                if answer != CommentCheck::Unknown || freshness == Freshness::Offline {
                    if answer == CommentCheck::Unknown {
                        offline_stale += usize::from(stale_negative);
                        offline_missing += usize::from(!stale_negative);
                    }
                    batch.results[index] = answer;
                    continue;
                }
            }
            queue.push((index, repo.clone(), *number));
        }
        if offline_missing > 0 {
            batch.partial = true;
            batch.warnings.push(format!(
                "{offline_missing} issue(s) have no cached comment check that settles the requested period offline; rerun online to check their applications"
            ));
        }
        if offline_stale > 0 {
            batch.partial = true;
            batch.warnings.push(format!(
                "{offline_stale} issue(s) have only a comment check older than github_ttl that found no application, which offline mode cannot repeat, so whether you applied since is unknown; rerun online to check again"
            ));
        }
        if queue.is_empty() {
            return Ok(batch);
        }
        match self.token().map(str::to_owned) {
            Some(token) => {
                for chunk in queue.chunks(COMMENT_BATCH) {
                    self.graphql_comments(store, login, &token, chunk, (now, window), &mut batch)?;
                }
            }
            None => {
                batch.warnings.push(UNAUTHENTICATED.into());
                for (index, repo, number) in &queue {
                    let dates = self.rest_comments(login, repo, *number, &mut batch, window);
                    let check = dates.check(window);
                    if dates.complete || !dates.dates.is_empty() {
                        dates.save(store, &comment_key(login, repo, *number)?, now)?;
                    }
                    batch.results[*index] = check;
                }
            }
        }
        Ok(batch)
    }

    /// The bool distinguishes an expired negative read from absent evidence
    /// for the offline warning. An older single-date cache proves a match but
    /// cannot disprove a repeat later in a wave.
    fn cached_application(
        &self,
        store: &Store,
        login: &str,
        (repo, number): (&str, u64),
        direct: Option<&CachedRow>,
        window: Option<Window>,
        now: DateTime<Utc>,
    ) -> Result<(CommentCheck, bool)> {
        let covers = |at: DateTime<Utc>| {
            self.trusts_negative(at, Freshness::Default, now)
                && window.is_none_or(|w| {
                    at >= w.since && w.until.is_none_or(|end| now < end || at >= end)
                })
        };
        let mut answer = CommentCheck::Unknown;
        let mut stale = false;
        if let Some(row) = direct {
            let dates = CommentDates::from_cache(&row.body)?;
            answer = dates.check(window);
            // GitHub serves direct pages oldest first. A first application at
            // or after the end excludes the issue even from an older cache.
            if let Some(end) = window.and_then(|w| w.until) {
                if dates.dates.iter().min().is_some_and(|first| *first >= end) {
                    return Ok((CommentCheck::NotApplied, false));
                }
            }
            if matches!(answer, CommentCheck::Applied(_)) {
                return Ok((answer, false));
            }
            if answer == CommentCheck::NotApplied && !covers(row.fetched_at) {
                stale = true;
                answer = CommentCheck::Unknown;
            }
        }
        let Some(window) = window else {
            return Ok((answer, stale));
        };
        // Activity and timeline reads already retain individual reapplications.
        let Some((dates, at)) =
            crate::github::activity::cached_applicant_dates(store, repo, number, login)?
        else {
            return Ok((answer, stale));
        };
        if at > now
            || at < window.since
            || (answer == CommentCheck::NotApplied && direct.is_some_and(|row| row.fetched_at > at))
        {
            return Ok((answer, stale));
        }
        match dates.check(Some(window)) {
            hit @ CommentCheck::Applied(_) => Ok((hit, false)),
            CommentCheck::NotApplied if covers(at) => Ok((CommentCheck::NotApplied, false)),
            _ => Ok((answer, stale)),
        }
    }

    fn stop(&self, batch: &mut CommentBatch, error: &anyhow::Error) {
        batch.partial = true;
        if error.downcast_ref::<BudgetExhausted>().is_some() {
            batch.warnings.push(BUDGET.into());
            self.halted.get_or_init(|| BUDGET.into());
        } else {
            let reason = format!("reading comments stopped: {}", halt_reason(error));
            batch
                .warnings
                .push(self.halted.get_or_init(|| reason).clone());
        }
    }

    fn graphql_comments(
        &self,
        store: &Store,
        login: &str,
        token: &str,
        chunk: &[(usize, String, u64)],
        read: (DateTime<Utc>, Option<Window>),
        batch: &mut CommentBatch,
    ) -> Result<()> {
        let (now, window) = read;
        if let Some(reason) = self.halted.get() {
            batch.partial = true;
            batch.warnings.push(reason.clone());
            return Ok(());
        }
        let issues: Vec<_> = chunk
            .iter()
            .map(|(_, repo, number)| (repo.as_str(), *number))
            .collect();
        let (body, aliases) = comments_query(&issues);
        let request = GraphQlRequest {
            bearer_token: token.to_owned(),
            body: serde_json::to_vec(&body)?,
        };
        let response = match self.gateway.github_graphql::<Value>(&request) {
            Ok(response) => response,
            Err(error) => {
                self.stop(batch, &error);
                return Ok(());
            }
        };
        let body = response.body.unwrap_or(Value::Null);
        let errors = body["errors"].as_array().map_or(&[][..], Vec::as_slice);
        let rate_limited = errors.iter().any(|error| {
            error["type"] == "RATE_LIMITED"
                || error["message"]
                    .as_str()
                    .is_some_and(|message| message.to_ascii_lowercase().contains("rate limit"))
        });
        let pathless = errors
            .iter()
            .any(|error| error["path"].as_array().is_none_or(|path| path.is_empty()));
        let data = body["data"]
            .as_object()
            .filter(|_| !pathless && !rate_limited);
        let Some(data) = data else {
            batch.partial = true;
            let reason = if rate_limited {
                "GitHub's rate limit is used up; reading comments stopped".to_owned()
            } else {
                let message = errors
                    .first()
                    .and_then(|error| error["message"].as_str())
                    .unwrap_or("no data");
                format!("GitHub could not read comments: {}", short(message))
            };
            batch.warnings.push(reason.clone());
            if rate_limited {
                self.halted.get_or_init(|| reason);
            }
            return Ok(());
        };
        for ((index, repo, number), (repo_alias, issue_alias)) in chunk.iter().zip(&aliases) {
            let node = &data.get(repo_alias).unwrap_or(&Value::Null)[issue_alias.as_str()];
            let error = errors.iter().find(|error| {
                error["path"].as_array().is_some_and(|path| {
                    path.first().and_then(Value::as_str) == Some(repo_alias)
                        && path
                            .get(1)
                            .is_none_or(|at| at.as_str() == Some(issue_alias.as_str()))
                })
            });
            let mut dates = CommentDates::default();
            let check = match (node.is_null(), error) {
                (true, Some(error)) if error["type"] == "NOT_FOUND" => {
                    dates.complete = true;
                    CommentCheck::NotApplied
                }
                (_, Some(error)) => {
                    batch.partial = true;
                    batch.warnings.push(format!(
                        "GitHub could not read the comments of {repo}#{number}: {}",
                        short(error["message"].as_str().unwrap_or("unknown error"))
                    ));
                    CommentCheck::Unknown
                }
                (true, None) => {
                    batch.partial = true;
                    batch
                        .warnings
                        .push(format!("GitHub returned no comments for {repo}#{number}"));
                    CommentCheck::Unknown
                }
                (false, None) => match application_dates(&node["comments"]["nodes"], login) {
                    Some(found) => {
                        dates.dates = found;
                        dates.complete = node["comments"]["pageInfo"]["hasNextPage"] == false;
                        let check = dates.check(window);
                        if check == CommentCheck::Unknown {
                            batch.partial = true;
                            batch.warnings.push(format!(
                                "{repo}#{number} has more than {COMMENTS_PER_PAGE} comments; only the first {COMMENTS_PER_PAGE} were read for an application"
                            ));
                        }
                        check
                    }
                    None => {
                        batch.partial = true;
                        batch.warnings.push(format!(
                            "GitHub returned unexpected comments for {repo}#{number}"
                        ));
                        CommentCheck::Unknown
                    }
                },
            };
            if dates.complete || !dates.dates.is_empty() {
                dates.save(store, &comment_key(login, repo, *number)?, now)?;
            }
            batch.results[*index] = check;
        }
        Ok(())
    }

    fn rest_comments(
        &self,
        login: &str,
        repo: &str,
        number: u64,
        batch: &mut CommentBatch,
        window: Option<Window>,
    ) -> CommentDates {
        let mut dates = CommentDates::default();
        let mut next = Some(format!(
            "https://{HOST}/repos/{}/issues/{number}/comments?per_page={COMMENTS_PER_PAGE}",
            repo.to_ascii_lowercase()
        ));
        let mut pages = 0;
        while let Some(url) = next.take() {
            if let Some(reason) = self.halted.get() {
                batch.partial = true;
                batch.warnings.push(reason.clone());
                return dates;
            }
            if pages == REST_COMMENT_PAGES || !safe_comments_url(&url) {
                batch.partial = true;
                batch.warnings.push(format!(
                    "{repo}#{number} has more than {} comments; only the first ones were read for an application",
                    REST_COMMENT_PAGES as u32 * COMMENTS_PER_PAGE
                ));
                return dates;
            }
            pages += 1;
            let mut request = GetRequest::new(url);
            request.bearer_token = self.token().map(str::to_owned);
            request.accept = Some("application/vnd.github+json".into());
            let response = match self.gateway.get_json::<Value>(request) {
                Ok(response) => response,
                Err(error)
                    if error
                        .downcast_ref::<HttpStatus>()
                        .is_some_and(|status| status.status == 410) =>
                {
                    return CommentDates {
                        dates: vec![],
                        complete: true,
                    };
                }
                Err(error) => {
                    let halts = error
                        .downcast_ref::<HttpStatus>()
                        .is_none_or(|error| matches!(error.status, 401 | 403 | 429 | 500..=599));
                    if halts {
                        self.stop(batch, &error);
                    } else {
                        batch.partial = true;
                        batch.warnings.push(format!(
                            "GitHub could not read the comments of {repo}#{number}: {error:#}"
                        ));
                    }
                    return dates;
                }
            };
            if response.status == 404 {
                return CommentDates {
                    dates: vec![],
                    complete: true,
                };
            }
            let Some(body) = response.body else {
                batch.partial = true;
                batch
                    .warnings
                    .push(format!("GitHub returned no comments for {repo}#{number}"));
                return dates;
            };
            match application_dates(&body, login) {
                Some(found) => {
                    dates.dates.extend(found);
                    next = next_url(&response.headers).map(String::from);
                    dates.complete = next.is_none();
                    if dates.check(window) != CommentCheck::Unknown {
                        return dates;
                    }
                }
                None => {
                    batch.partial = true;
                    batch.warnings.push(format!(
                        "GitHub returned unexpected comments for {repo}#{number}"
                    ));
                    return dates;
                }
            }
        }
        dates
    }
}

/// The applications on one page of GitHub search results; pull requests
/// are left out. `None` when the page is not a search result.
pub fn parse_search_page(body: &Value) -> Option<Vec<Application>> {
    Some(
        body["items"]
            .as_array()?
            .iter()
            .filter_map(parse_search_item)
            .collect(),
    )
}

fn assignees_verified(item: &Value) -> bool {
    let named = |user: &Value| {
        user["login"]
            .as_str()
            .is_some_and(|name| !name.trim().is_empty())
    };
    item["assignees"].as_array().is_some_and(|users| {
        users.iter().all(named)
            && (item["assignee"].is_null()
                || users
                    .iter()
                    .any(|user| user["login"] == item["assignee"]["login"]))
    })
}

fn parse_search_item(item: &Value) -> Option<Application> {
    if item.get("pull_request").is_some_and(|pr| !pr.is_null()) {
        return None;
    }
    let repo = item["repository_url"]
        .as_str()?
        .strip_prefix("https://api.github.com/repos/")?;
    let (owner, name) = repo.split_once('/')?;
    let segment = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    if !segment(owner) || !segment(name) {
        return None;
    }
    let number = item["number"].as_u64().filter(|number| *number > 0)?;
    let mut assignees: Vec<String> = item["assignees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|user| user["login"].as_str().map(str::to_owned))
        .collect();
    if let Some(assignee) = item["assignee"]["login"].as_str() {
        if !assignees
            .iter()
            .any(|known| known.eq_ignore_ascii_case(assignee))
        {
            assignees.push(assignee.to_owned());
        }
    }
    Some(Application {
        repo: repo.to_owned(),
        number,
        title: item["title"].as_str().unwrap_or_default().to_owned(),
        state: item["state"].as_str()?.to_ascii_lowercase(),
        assignees,
        url: item["html_url"].as_str().map(str::to_owned),
        updated_at: time(&item["updated_at"]),
        applied_at: None,
    })
}

/// The time of `login`'s first application comment among `comments`, a
/// REST array or GraphQL `nodes`: `Some(None)` when there is none, and
/// `None` when `comments` is not a list of comments. Whether a comment is
/// an application is [`crate::applications::applicant`]'s call.
pub fn find_application(comments: &Value, login: &str) -> Option<Option<DateTime<Utc>>> {
    Some(application_dates(comments, login)?.into_iter().min())
}

fn application_dates(comments: &Value, login: &str) -> Option<Vec<DateTime<Utc>>> {
    let comments = comments.as_array()?;
    Some(
        comments
            .iter()
            .filter_map(|comment| {
                let graphql = comment.get("author").is_some();
                let comment_view = Comment {
                    author: if graphql {
                        comment["author"]["login"].as_str()
                    } else {
                        comment["user"]["login"].as_str()
                    },
                    bot: comment["author"]["__typename"] == "Bot"
                        || comment["user"]["type"] == "Bot",
                    created_at: time(&comment["createdAt"])
                        .or_else(|| time(&comment["created_at"])),
                    body: comment["body"].as_str().unwrap_or_default(),
                };
                applicant(&comment_view)
                    .filter(|author| author.eq_ignore_ascii_case(login))
                    .and(comment_view.created_at)
            })
            .collect(),
    )
}

/// One query reading the first comments of every issue. Repository names
/// travel as variables; aliases and numbers are generated here. Returns the
/// body and each issue's `(repository alias, issue alias)`.
fn comments_query(issues: &[(&str, u64)]) -> (Value, Vec<(String, String)>) {
    let mut repos: Vec<(String, Vec<u64>)> = Vec::new();
    let mut aliases = Vec::with_capacity(issues.len());
    for (repo, number) in issues {
        let repo = repo.to_ascii_lowercase();
        let slot = repos
            .iter()
            .position(|(known, _)| *known == repo)
            .unwrap_or_else(|| {
                repos.push((repo, Vec::new()));
                repos.len() - 1
            });
        if !repos[slot].1.contains(number) {
            repos[slot].1.push(*number);
        }
        aliases.push((format!("r{slot}"), format!("i{number}")));
    }
    let mut declared = Vec::new();
    let mut selections = String::new();
    let mut variables = Map::new();
    for (slot, (repo, numbers)) in repos.iter().enumerate() {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
        declared.push(format!("$o{slot}:String!,$n{slot}:String!"));
        variables.insert(format!("o{slot}"), owner.into());
        variables.insert(format!("n{slot}"), name.into());
        selections.push_str(&format!(
            "r{slot}:repository(owner:$o{slot},name:$n{slot}){{"
        ));
        for number in numbers {
            selections.push_str(&format!("i{number}:issue(number:{number}){{...C}} "));
        }
        selections.push('}');
    }
    let query = format!(
        "query({}){{{selections}}} fragment C on Issue{{comments(first:{COMMENTS_PER_PAGE}){{pageInfo{{hasNextPage}} nodes{{author{{__typename login}} body createdAt}}}}}}",
        declared.join(",")
    );
    (json!({ "query": query, "variables": variables }), aliases)
}

fn search_url(login: &str) -> Result<Url> {
    let query = format!("commenter:{login} \"{APPLIED_PHRASE}\" in:comments is:issue");
    Ok(Url::parse_with_params(
        &format!("https://{HOST}/search/issues"),
        [("q", query.as_str()), ("per_page", "100")],
    )?)
}

fn search_key(login: &str) -> String {
    format!("applied:search:{}", login.to_ascii_lowercase())
}

fn comment_key(login: &str, repo: &str, number: u64) -> Result<String> {
    let (owner, name) = repo
        .split_once('/')
        .context("repository must be owner/name")?;
    // Wave's names reach a REST path: only plain GitHub names are used.
    let segment = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    ensure!(
        segment(owner) && segment(name) && number > 0 && number <= i32::MAX as u64,
        "invalid GitHub issue {repo}#{number}"
    );
    Ok(format!(
        "applied:comments:{}:{}#{number}",
        login.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

fn write_check(
    store: &Store,
    login: &str,
    repo: &str,
    number: u64,
    check: CommentCheck,
    now: DateTime<Utc>,
) -> Result<()> {
    let applied_at = match check {
        CommentCheck::Applied(at) => Some(at.to_rfc3339_opts(SecondsFormat::Secs, true)),
        _ => None,
    };
    write_row(
        store,
        &comment_key(login, repo, number)?,
        &json!({ "applied_at": applied_at }),
        now,
    )
}

/// What a cached comment read found for `login` on `repo#number`, however
/// old, and when it was made; `None` when nothing is cached. A read that
/// found no application holds only as [`AppliedClient::trusts_negative`]
/// says.
pub fn cached_comment_check(
    store: &Store,
    login: &str,
    repo: &str,
    number: u64,
) -> Result<Option<(CommentCheck, DateTime<Utc>)>> {
    let Ok(key) = comment_key(login, repo, number) else {
        return Ok(None);
    };
    Ok(read_row(store, &key)?.map(|row| {
        let check = row.body["applied_at"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map_or(CommentCheck::NotApplied, |at| {
                CommentCheck::Applied(at.with_timezone(&Utc))
            });
        (check, row.fetched_at)
    }))
}

/// Directly observed application times for fallback when timeline history is
/// incomplete. Older cache entries contribute their single known date.
pub fn cached_application_times(
    store: &Store,
    login: &str,
    repo: &str,
    number: u64,
) -> Result<Vec<DateTime<Utc>>> {
    let Ok(key) = comment_key(login, repo, number) else {
        return Ok(Vec::new());
    };
    match read_row(store, &key)? {
        Some(row) => Ok(CommentDates::from_cache(&row.body)?.dates),
        None => Ok(Vec::new()),
    }
}

/// Records what reading `repo#number`'s comments found for `login`, as
/// [`AppliedClient::comments`] does: later runs within the TTL, and offline
/// ones, read it back.
pub fn cache_comment_check(
    store: &Store,
    login: &str,
    repo: &str,
    number: u64,
    applied_at: Option<DateTime<Utc>>,
    as_of: DateTime<Utc>,
) -> Result<()> {
    let check = applied_at.map_or(CommentCheck::NotApplied, CommentCheck::Applied);
    write_check(store, login, repo, number, check, as_of)
}

/// Records a finished search for `login`'s applications made at `as_of`, as
/// [`AppliedClient::applications`] does.
pub fn cache_applications(
    store: &Store,
    login: &str,
    applications: &[Application],
    as_of: DateTime<Utc>,
) -> Result<()> {
    validate_login(login)?;
    let search = CachedSearch {
        login: login.to_owned(),
        applications: applications.to_vec(),
        verified_assignees: applications.iter().map(Application::key).collect(),
        complete: true,
        truncated: false,
    };
    write_row(
        store,
        &search_key(login),
        &serde_json::to_value(&search)?,
        as_of,
    )
}

/// Records `login` as the GitHub login of `token`, as
/// [`AppliedClient::login`] does: under a fingerprint of the token, and as
/// the last login seen. Without a token it is recorded as the last login
/// only, as versions before fingerprints did.
pub fn cache_login(
    store: &Store,
    login: &str,
    token: Option<&str>,
    as_of: DateTime<Utc>,
) -> Result<()> {
    validate_login(login)?;
    write_viewer(store, login, token, as_of)
}

/// A non-secret fingerprint of a GitHub token: the first 16 hex digits of
/// its SHA-256. The token itself is never stored.
pub fn token_fingerprint(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn viewer_key(fingerprint: &str) -> String {
    format!("{VIEWER_KEY}:{fingerprint}")
}

fn viewer_login(row: &CachedRow) -> Option<String> {
    row.body["login"].as_str().map(str::to_owned)
}

fn write_viewer(
    store: &Store,
    login: &str,
    token: Option<&str>,
    as_of: DateTime<Utc>,
) -> Result<()> {
    let fingerprint = token.map(token_fingerprint);
    if let Some(fingerprint) = &fingerprint {
        write_row(
            store,
            &viewer_key(fingerprint),
            &json!({ "login": login }),
            as_of,
        )?;
    }
    write_row(
        store,
        VIEWER_KEY,
        &json!({ "login": login, "token": fingerprint }),
        as_of,
    )
}

fn read_search(store: &Store, key: &str) -> Result<Option<(CachedSearch, DateTime<Utc>)>> {
    read_row(store, key)?
        .map(|row| {
            Ok((
                serde_json::from_value(row.body).context("invalid cached applications")?,
                row.fetched_at,
            ))
        })
        .transpose()
}

fn read_row(store: &Store, key: &str) -> Result<Option<CachedRow>> {
    let row: Option<(String, String)> = store
        .conn
        .query_row(
            "SELECT body,fetched_at FROM github_cache WHERE url=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(body, fetched_at)| {
        Ok(CachedRow {
            body: serde_json::from_str(&body).context("invalid cached GitHub response")?,
            fetched_at: fetched_at
                .parse()
                .context("invalid GitHub cache timestamp")?,
        })
    })
    .transpose()
}

fn write_row(store: &Store, key: &str, body: &Value, fetched_at: DateTime<Utc>) -> Result<()> {
    store.conn.execute(
        "INSERT INTO github_cache(url,etag,body,fetched_at,next) VALUES(?1,NULL,?2,?3,NULL)
         ON CONFLICT(url) DO UPDATE SET etag=NULL,body=excluded.body,
         fetched_at=excluded.fetched_at,next=NULL
         WHERE excluded.fetched_at>=github_cache.fetched_at",
        params![
            key,
            serde_json::to_string(body)?,
            fetched_at.to_rfc3339_opts(SecondsFormat::Nanos, true)
        ],
    )?;
    Ok(())
}

fn time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn short(message: &str) -> String {
    message
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(200)
        .collect()
}

fn halt_reason_text(what: &str) -> String {
    format!("GitHub request failed while {what}")
}

/// Why a request failed, without the token.
fn halt_reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<HttpStatus>() {
        Some(HttpStatus { status: 401, .. }) => {
            "GitHub rejected the token (HTTP 401); check GITHUB_TOKEN/GH_TOKEN or run `gh auth login`".into()
        }
        Some(HttpStatus {
            status: status @ (403 | 429),
            retry_after: Some(delay),
            ..
        }) => format!(
            "GitHub's rate limit is used up (HTTP {status}, retry in {}s)",
            delay.as_secs_f64().ceil()
        ),
        Some(HttpStatus { status: 403, .. }) => {
            "GitHub refused the request (HTTP 403): the token may lack access, or a rate limit applies".into()
        }
        Some(HttpStatus { status, .. }) => format!("GitHub answered HTTP {status}"),
        None => format!("{error:#}"),
    }
}

fn next_url(headers: &header::HeaderMap) -> Option<Url> {
    headers
        .get_all(header::LINK)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(','))
        .find_map(|part| {
            let (url, parameters) = part.trim().strip_prefix('<')?.split_once('>')?;
            parameters
                .split(';')
                .any(|parameter| {
                    parameter
                        .trim()
                        .split_once('=')
                        .is_some_and(|(key, value)| {
                            key.trim() == "rel"
                                && value
                                    .trim()
                                    .trim_matches('"')
                                    .split_whitespace()
                                    .any(|rel| rel == "next")
                        })
                })
                .then_some(url)
        })
        .and_then(|url| Url::parse(url).ok())
        .filter(|url| safe_url(url, "/search/issues") || safe_url(url, "/comments"))
}

fn safe_url(url: &Url, suffix: &str) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.path().ends_with(suffix)
}

fn safe_comments_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| safe_url(&url, "/comments"))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use reqwest::header::{HeaderMap, LINK};

    use super::*;
    use crate::gateway::{HostPolicy, HttpResponse, HttpTransport, TransportError};

    const TTL: Duration = Duration::from_secs(1800);
    const LOGIN: &str = "fixture-user";

    fn now() -> DateTime<Utc> {
        "2026-12-16T12:00:00Z".parse().unwrap()
    }

    /// A response to a request whose URL starts with the prefix: status,
    /// `Link` header, and body.
    type Response = (String, u16, Option<String>, Value);

    /// Scripted responses by URL prefix, in order.
    struct Transport {
        exchanges: Mutex<VecDeque<Response>>,
        token: Option<&'static str>,
        posted: Arc<Mutex<Vec<Value>>>,
    }

    impl Transport {
        fn respond(&self, url: &Url) -> HttpResponse {
            let (prefix, status, link, body) = self
                .exchanges
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| panic!("unexpected request to {url}"));
            assert!(url.as_str().starts_with(&prefix), "{url} vs {prefix}");
            let mut headers = HeaderMap::new();
            if let Some(link) = link {
                headers.insert(LINK, link.parse().unwrap());
            }
            HttpResponse {
                status,
                headers,
                body: serde_json::to_vec(&body).unwrap(),
            }
        }
    }

    impl HttpTransport for Transport {
        fn get(
            &self,
            request: &GetRequest,
            url: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            assert_eq!(request.bearer_token.as_deref(), self.token);
            Ok(self.respond(url))
        }

        fn post_graphql(
            &self,
            request: &GraphQlRequest,
            url: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            assert_eq!(Some(request.bearer_token.as_str()), self.token);
            self.posted
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&request.body).unwrap());
            Ok(self.respond(url))
        }
    }

    type Exchange = (&'static str, u16, Option<&'static str>, Value);

    fn scripted(
        budget: u32,
        token: Option<&'static str>,
        exchanges: Vec<Exchange>,
    ) -> (AppliedClient, Arc<Mutex<Vec<Value>>>) {
        let posted = Arc::new(Mutex::new(Vec::new()));
        let transport = Transport {
            exchanges: Mutex::new(
                exchanges
                    .into_iter()
                    .map(|(url, status, link, body)| {
                        (url.to_owned(), status, link.map(str::to_owned), body)
                    })
                    .collect(),
            ),
            token,
            posted: Arc::clone(&posted),
        };
        let gateway =
            Arc::new(Gateway::with_transport(budget, HostPolicy::default(), transport).unwrap());
        (
            AppliedClient::with_token(gateway, TTL, token.map(str::to_owned)),
            posted,
        )
    }

    fn item(repo: &str, number: u64, state: &str, assignees: &[&str]) -> Value {
        json!({
            "repository_url": format!("https://api.github.com/repos/{repo}"),
            "number": number,
            "title": format!("Issue {number}"),
            "state": state,
            "assignees": assignees.iter().map(|login| json!({"login": login})).collect::<Vec<_>>(),
            "html_url": format!("https://github.com/{repo}/issues/{number}"),
            "updated_at": "2026-12-10T00:00:00Z",
        })
    }

    #[test]
    fn filters_without_exclude_applied_parse_and_serialize_as_before() {
        use crate::filter::Filter;
        let old: Filter = toml::from_str("state = \"open\"\nassigned = false\n").unwrap();
        assert!(!old.exclude_applied);
        assert_eq!(
            old,
            Filter {
                assigned: Some(false),
                ..Filter::default()
            }
        );
        // Omitted when false, so saved presets and discovery names keep their form.
        let encoded = serde_json::to_value(&old).unwrap();
        assert!(encoded.get("exclude_applied").is_none());
        let new: Filter = toml::from_str("exclude_applied = true\n").unwrap();
        assert!(new.exclude_applied);
        assert!(toml::to_string(&new)
            .unwrap()
            .contains("exclude_applied = true"));
    }

    #[test]
    fn search_results_keep_issues_and_drop_pull_requests_and_odd_rows() {
        let mut pr = item("org/one", 2, "open", &[]);
        pr["pull_request"] = json!({"url": "https://api.github.com/repos/org/one/pulls/2"});
        let body = json!({
            "total_count": 4,
            "incomplete_results": false,
            "items": [
                item("org/one", 1, "OPEN", &["fixture-user"]),
                pr,
                {"repository_url": "https://example.com/repos/a/b", "number": 3, "state": "open"},
                item("Org-Two/repo.rs", 9, "closed", &[]),
            ],
        });
        let apps = parse_search_page(&body).unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!((apps[0].repo.as_str(), apps[0].number), ("org/one", 1));
        assert_eq!(apps[0].state, "open");
        assert!(apps[0].assigned_to("Fixture-User"));
        assert_eq!(apps[1].org(), "Org-Two");
        assert_eq!(
            apps[1].url.as_deref(),
            Some("https://github.com/Org-Two/repo.rs/issues/9")
        );
        assert_eq!(
            apps[1].updated_at,
            Some("2026-12-10T00:00:00Z".parse().unwrap())
        );
        assert!(parse_search_page(&json!({"message": "Validation Failed"})).is_none());
    }

    #[test]
    fn statuses_count_per_org_and_pending_applications() {
        let app = |repo: &str, state: &str, assignees: &[&str]| Application {
            repo: repo.into(),
            number: 1,
            title: String::new(),
            state: state.into(),
            assignees: assignees.iter().map(|login| (*login).to_owned()).collect(),
            url: None,
            updated_at: None,
            applied_at: None,
        };
        let apps = [
            app("big/a", "open", &[LOGIN]),
            app("big/b", "closed", &[LOGIN]),
            app("big/c", "open", &[]),
            app("BIG/d", "open", &["someone-else"]),
            app("big/e", "closed", &[]),
            app("small/x", "open", &[]),
        ];
        let statuses: Vec<_> = apps.iter().map(|app| status(app, LOGIN, None)).collect();
        use ApplicationStatus::*;
        assert_eq!(
            statuses,
            [Assigned, Assigned, Pending, Pending, Closed, Pending]
        );
        // Wave can know of an assignment GitHub does not show.
        assert_eq!(status(&apps[2], LOGIN, Some("FIXTURE-USER")), Assigned);

        let summary = summarize(
            LOGIN,
            apps.iter().zip(&statuses).map(|(app, s)| (app.org(), *s)),
        );
        assert_eq!(
            (
                summary.applications,
                summary.pending,
                summary.assigned,
                summary.closed
            ),
            (6, 3, 2, 1)
        );
        assert_eq!(summary.orgs.len(), 2);
        assert_eq!(
            summary.orgs[0],
            OrgCount {
                org: "big".into(),
                applications: 5,
                pending: 2,
                assigned: 2,
                closed: 1
            }
        );
        assert_eq!(summary.orgs[1].org, "small");
        let warnings = limit_warnings(&summary, true);
        assert_eq!(warnings.len(), 0, "{warnings:?}");
    }

    #[test]
    fn limits_warn_at_and_over_the_drips_limits() {
        let pending = (0..15).map(|_| ("org", ApplicationStatus::Pending));
        let summary = summarize(LOGIN, pending);
        assert_eq!(limit_warnings(&summary, false).len(), 1);
        let warnings = limit_warnings(&summary, true);
        assert!(
            warnings[0].starts_with("15 pending applications"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("reach the Drips limit of 15"));
        // 15 pending in one org also exceed what one org can assign.
        assert!(warnings[1].contains("at most 4 more can be assigned"));

        let over = summarize(
            LOGIN,
            (0..16).map(|i| {
                (
                    if i % 2 == 0 { "a" } else { "b" },
                    ApplicationStatus::Pending,
                )
            }),
        );
        assert!(limit_warnings(&over, false)[0].contains("exceed the Drips limit of 15"));

        let assigned = summarize(
            LOGIN,
            [("a", ApplicationStatus::Assigned); 4]
                .into_iter()
                .chain([("b", ApplicationStatus::Assigned); 5])
                .chain([("c", ApplicationStatus::Assigned); 3])
                .chain([("c", ApplicationStatus::Pending); 2]),
        );
        let warnings = limit_warnings(&assigned, true);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings
            .iter()
            .any(|w| w.starts_with("b: 5 issues assigned to you exceed")));
        assert!(warnings
            .iter()
            .any(|w| w.starts_with("a: 4 issues assigned to you reach")));
        assert!(warnings
            .iter()
            .any(|w| w.starts_with("c: 3 assigned and 2 pending")
                && w.ends_with("at most 1 more can be assigned")));
    }

    #[test]
    fn windows_use_the_comment_time_or_rule_out_older_issues() {
        let window = Window {
            since: "2026-12-01T00:00:00Z".parse().unwrap(),
            until: Some("2026-12-15T00:00:00Z".parse().unwrap()),
        };
        let mut app = Application {
            repo: "o/r".into(),
            number: 1,
            title: String::new(),
            state: "open".into(),
            assignees: vec![],
            url: None,
            updated_at: Some("2026-11-20T00:00:00Z".parse().unwrap()),
            applied_at: None,
        };
        assert_eq!(window.contains(&app), Some(false));
        app.updated_at = Some("2026-12-16T00:00:00Z".parse().unwrap());
        assert_eq!(window.contains(&app), None);
        app.applied_at = Some("2026-12-14T23:59:59Z".parse().unwrap());
        assert_eq!(window.contains(&app), Some(true));
        app.applied_at = Some("2026-12-15T00:00:00Z".parse().unwrap());
        assert_eq!(window.contains(&app), Some(false));
    }

    #[test]
    fn since_accepts_durations_dates_and_times() {
        assert_eq!(
            parse_since("7d", now()).unwrap(),
            "2026-12-09T12:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            parse_since("2026-12-01", now()).unwrap(),
            "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            parse_since("2026-12-01T10:00:00+02:00", now()).unwrap(),
            "2026-12-01T08:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert!(parse_since("last week", now()).is_err());
    }

    #[test]
    fn logins_are_validated_before_they_reach_a_query() {
        for valid in ["fixture-user", "a", "A1-b2"] {
            assert!(validate_login(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "-a", "a-", "a b", "a\"", "repo:x", &"a".repeat(40)] {
            assert!(validate_login(invalid).is_err(), "{invalid}");
        }
        let url = search_url("fixture-user").unwrap();
        let query: Vec<_> = url.query_pairs().collect();
        assert_eq!(
            query[0].1,
            "commenter:fixture-user \"has applied to work on this issue\" in:comments is:issue"
        );
    }

    #[test]
    fn application_comments_are_found_by_author_and_phrase() {
        let comments = json!([
            {"user": {"login": "someone-else"}, "body": "@someone-else has applied to work on this issue", "created_at": "2026-12-01T00:00:00Z"},
            {"user": {"login": "fixture-user"}, "body": "Can I take this?", "created_at": "2026-12-02T00:00:00Z"},
            {"user": {"login": "Fixture-User"}, "body": "@fixture-user Has Applied to work on this issue as part of the Drips Wave program", "created_at": "2026-12-03T00:00:00Z"},
        ]);
        assert_eq!(
            find_application(&comments, LOGIN),
            Some(Some("2026-12-03T00:00:00Z".parse().unwrap()))
        );
        assert_eq!(find_application(&comments, "nobody"), Some(None));
        let graphql = json!([{"author": null, "body": "x", "createdAt": "2026-12-03T00:00:00Z"}]);
        assert_eq!(find_application(&graphql, LOGIN), Some(None));
        assert_eq!(find_application(&json!({}), LOGIN), None);
    }

    #[test]
    fn search_pages_are_followed_cached_and_served_offline() {
        let store = Store::memory().unwrap();
        let next = "<https://api.github.com/search/issues?q=x&per_page=100&page=2>; rel=\"next\"";
        let (client, _) = scripted(
            5,
            Some("fixture-token"),
            vec![
                (
                    "https://api.github.com/user",
                    200,
                    None,
                    json!({"login": LOGIN}),
                ),
                (
                    "https://api.github.com/search/issues?q=commenter",
                    200,
                    Some(next),
                    json!({"items": [item("org/one", 1, "open", &[])]}),
                ),
                (
                    "https://api.github.com/search/issues?q=x&per_page=100&page=2",
                    200,
                    None,
                    json!({"items": [item("org/two", 5, "open", &[]), item("org/one", 1, "open", &[])]}),
                ),
            ],
        );
        let login = client
            .login(&store, None, true, Freshness::Default, now())
            .unwrap();
        assert_eq!(login, LOGIN);
        let list = client
            .applications(&store, &login, Freshness::Default, now())
            .unwrap();
        assert!(list.complete && !list.partial, "{:?}", list.warnings);
        assert_eq!(list.applications.len(), 2);
        assert!(list.contains("ORG/two", 5));
        assert_eq!(client.gateway.metrics().requests, 3);

        // Within the TTL, and offline at any age, the cache answers.
        let (offline, _) = scripted(1, None, vec![]);
        let later = now() + chrono::TimeDelta::hours(2);
        assert_eq!(
            offline
                .login(&store, None, true, Freshness::Offline, later)
                .unwrap(),
            LOGIN
        );
        let cached = offline
            .applications(&store, LOGIN, Freshness::Offline, later)
            .unwrap();
        assert_eq!(cached.applications, list.applications);
        assert!(!cached.partial);
        assert!(cached.warnings[0].starts_with("using stale GitHub cache of applications"));
        let fresh = offline
            .applications(&store, LOGIN, Freshness::Default, now())
            .unwrap();
        assert_eq!(fresh.applications.len(), 2);
        assert_eq!(offline.gateway.metrics().requests, 0);
        assert!(
            offline
                .applications(&store, "other-user", Freshness::Offline, now())
                .unwrap()
                .partial
        );
    }

    #[test]
    fn without_a_token_or_user_there_is_nobody_to_look_for() {
        let store = Store::memory().unwrap();
        let (client, _) = scripted(1, None, vec![]);
        let error = client
            .login(&store, None, true, Freshness::Default, now())
            .unwrap_err();
        assert!(format!("{error}").contains("--user LOGIN"), "{error}");
        assert_eq!(
            client
                .login(&store, Some(LOGIN), true, Freshness::Default, now())
                .unwrap(),
            LOGIN
        );
        assert!(client
            .login(&store, Some("bad login"), true, Freshness::Default, now())
            .is_err());
        let error = client
            .login(&store, None, true, Freshness::Offline, now())
            .unwrap_err();
        assert!(format!("{error}").contains("offline"), "{error}");
        // Commands without --user do not suggest it.
        for freshness in [Freshness::Default, Freshness::Offline] {
            let error = client
                .login(&store, None, false, freshness, now())
                .unwrap_err();
            assert!(!format!("{error}").contains("--user"), "{error}");
        }
    }

    fn user_response(login: &str) -> Exchange {
        let body = json!({ "login": login });
        ("https://api.github.com/user", 200, None, body)
    }

    #[test]
    fn a_switched_token_learns_its_own_login_at_once() {
        let store = Store::memory().unwrap();
        let (first, _) = scripted(1, Some("token-a"), vec![user_response("account-a")]);
        assert_eq!(
            first
                .login(&store, None, false, Freshness::Default, now())
                .unwrap(),
            "account-a"
        );
        // Within the TTL another token is asked about, not given the first
        // one's login.
        let (second, _) = scripted(1, Some("token-b"), vec![user_response("account-b")]);
        assert_eq!(
            second
                .login(&store, None, false, Freshness::Default, now())
                .unwrap(),
            "account-b"
        );
        assert_eq!(second.gateway.metrics().requests, 1);
        // Switching back costs nothing: each token keeps its own entry.
        let (back, _) = scripted(1, Some("token-a"), vec![]);
        for freshness in [Freshness::Default, Freshness::Offline] {
            assert_eq!(
                back.login(&store, None, false, freshness, now()).unwrap(),
                "account-a"
            );
        }
        assert_eq!(
            back.cached_login(&store).unwrap().as_deref(),
            Some("account-a")
        );
        assert_eq!(back.gateway.metrics().requests, 0);
        // The token is never stored, only its fingerprint.
        let stored: Vec<String> = store
            .conn
            .prepare("SELECT url || body FROM github_cache")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(stored
            .iter()
            .all(|row| !row.contains("token-a") && !row.contains("token-b")));
        assert!(stored
            .iter()
            .any(|row| row.contains(&token_fingerprint("token-b"))));
        assert_eq!(token_fingerprint("token-a").len(), 16);
    }

    #[test]
    fn offline_a_new_token_does_not_take_another_token_s_login() {
        let store = Store::memory().unwrap();
        cache_login(&store, "account-a", Some("token-a"), now()).unwrap();
        let (other, _) = scripted(1, Some("token-b"), vec![]);
        for user_option in [true, false] {
            let error = other
                .login(&store, None, user_option, Freshness::Offline, now())
                .unwrap_err();
            let message = format!("{error}");
            assert!(message.contains("another GitHub token"), "{message}");
            assert_eq!(message.contains("--user LOGIN"), user_option, "{message}");
        }
        assert_eq!(other.cached_login(&store).unwrap(), None);
        let cost = other
            .search_cost(&store, None, Freshness::Default, now())
            .unwrap();
        assert_eq!((cost.identity, cost.login_known), (1, false));
        // Without any token the last login cached still serves offline and
        // online, as before.
        let (none, _) = scripted(1, None, vec![]);
        for freshness in [Freshness::Offline, Freshness::Default] {
            assert_eq!(
                none.login(&store, None, false, freshness, now()).unwrap(),
                "account-a"
            );
        }
        assert_eq!(other.gateway.metrics().requests, 0);
        assert_eq!(none.gateway.metrics().requests, 0);
    }

    #[test]
    fn a_login_cached_without_a_fingerprint_is_checked_once_online() {
        let store = Store::memory().unwrap();
        cache_login(&store, "account-a", None, now()).unwrap();
        // Offline it cannot be tied to a token, so it serves as before.
        let (offline, _) = scripted(1, Some("token-b"), vec![]);
        assert_eq!(
            offline
                .login(&store, None, false, Freshness::Offline, now())
                .unwrap(),
            "account-a"
        );
        assert_eq!(
            offline
                .search_cost(&store, None, Freshness::Default, now())
                .unwrap()
                .identity,
            1
        );
        // Online, even within the TTL, the token's login is read and kept.
        let (online, _) = scripted(1, Some("token-b"), vec![user_response("account-b")]);
        assert_eq!(
            online
                .login(&store, None, false, Freshness::Default, now())
                .unwrap(),
            "account-b"
        );
        let (again, _) = scripted(1, Some("token-b"), vec![]);
        assert_eq!(
            again
                .login(&store, None, false, Freshness::Default, now())
                .unwrap(),
            "account-b"
        );
        assert_eq!(again.gateway.metrics().requests, 0);
    }

    #[test]
    fn missing_or_malformed_search_assignees_are_not_confirmed_empty() {
        let store = Store::memory().unwrap();
        let mut absent = item("org/one", 2, "open", &[]);
        absent.as_object_mut().unwrap().remove("assignees");
        let mut opaque = item("org/one", 3, "open", &[]);
        opaque["assignees"] = json!([{"id":1}]);
        let mut inconsistent = item("org/one", 4, "open", &[]);
        inconsistent["assignee"] = json!({"login":"another"});
        let (client, _) = scripted(
            1,
            Some("fixture-token"),
            vec![(
                "https://api.github.com/search/issues",
                200,
                None,
                json!({"items":[item("org/one", 1, "open", &[]), absent, opaque, inconsistent,
                item("org/one", 5, "open", &[]), item("org/one", 5, "open", &["another"])]}),
            )],
        );
        for policy in [Freshness::Default, Freshness::Offline] {
            let list = client.applications(&store, LOGIN, policy, now()).unwrap();
            assert_eq!(list.applications.len(), 5);
            for app in &list.applications {
                assert_eq!(list.assignees_verified(app), app.number == 1);
            }
        }
        let key = search_key(LOGIN);
        let mut legacy = read_row(&store, &key).unwrap().unwrap().body;
        legacy.as_object_mut().unwrap().remove("verified_assignees");
        write_row(&store, &key, &legacy, now()).unwrap();
        let list = client
            .applications(&store, LOGIN, Freshness::Offline, now())
            .unwrap();
        assert!(!list.assignees_verified(&list.applications[0]));
    }

    #[test]
    fn a_short_or_duplicate_search_stays_incomplete_in_the_cache() {
        let next = "<https://api.github.com/search/issues?q=x&page=2>; rel=\"next\"";
        let url = "https://api.github.com/search/issues";
        for link in [None, Some(next)] {
            let store = Store::memory().unwrap();
            let mut requests = vec![(
                url,
                200,
                link,
                json!({"total_count": 2, "items": [item("org/one", 1, "open", &[])]}),
            )];
            if link.is_some() {
                requests.push((
                    url,
                    200,
                    None,
                    json!({
                        "total_count": 1, "items": [item("Org/One", 1, "open", &[])]
                    }),
                ));
            }
            let (client, _) = scripted(2, Some("fixture-token"), requests);
            for policy in [Freshness::Default, Freshness::Offline] {
                let list = client.applications(&store, LOGIN, policy, now()).unwrap();
                assert_eq!(list.applications.len(), 1);
                assert!(list.partial && !list.complete, "{:?}", list.warnings);
            }
        }
    }

    #[test]
    fn an_incomplete_search_stays_partial_when_read_back_from_the_cache() {
        let store = Store::memory().unwrap();
        let (client, _) = scripted(
            1,
            Some("fixture-token"),
            vec![(
                "https://api.github.com/search/issues?q=commenter",
                200,
                None,
                json!({"incomplete_results": true, "items": [item("org/one", 1, "open", &[])]}),
            )],
        );
        let list = client
            .applications(&store, LOGIN, Freshness::Default, now())
            .unwrap();
        assert!(list.partial && !list.complete, "{:?}", list.warnings);

        // Within the TTL, and offline, the cached search is still partial.
        let (offline, _) = scripted(1, None, vec![]);
        for freshness in [Freshness::Default, Freshness::Offline] {
            let cached = offline
                .applications(&store, LOGIN, freshness, now())
                .unwrap();
            assert_eq!(cached.applications.len(), 1);
            assert!(cached.partial && !cached.complete);
            assert!(
                cached
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("incomplete results")),
                "{:?}",
                cached.warnings
            );
        }
        assert_eq!(offline.gateway.metrics().requests, 0);
    }

    #[test]
    fn repository_names_outside_github_s_alphabet_are_never_requested() {
        let store = Store::memory().unwrap();
        // No response is scripted: any request would panic.
        let (client, _) = scripted(5, None, vec![]);
        let issues: Vec<(String, u64)> = vec![
            ("../x".into(), 1),
            ("o/..".into(), 2),
            ("o/r?x=1".into(), 3),
            ("o/r/../s".into(), 4),
            ("o/".into(), 5),
        ];
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Default, now())
            .unwrap();
        assert!(batch
            .results
            .iter()
            .all(|check| *check == CommentCheck::NotApplied));
        assert_eq!(client.gateway.metrics().requests, 0);
    }

    #[test]
    fn a_spent_budget_keeps_the_search_partial() {
        let store = Store::memory().unwrap();
        let (client, _) = scripted(0, None, vec![]);
        let list = client
            .applications(&store, LOGIN, Freshness::Default, now())
            .unwrap();
        assert!(list.partial && list.applications.is_empty());
        assert!(
            list.warnings.iter().any(|warning| warning == BUDGET),
            "{:?}",
            list.warnings
        );
    }

    #[test]
    fn comments_are_read_in_one_graphql_batch_and_cached() {
        let store = Store::memory().unwrap();
        let data = json!({"data": {
            "r0": {
                "i1": {"comments": {"pageInfo": {"hasNextPage": false}, "nodes": [
                    {"author": {"login": LOGIN}, "body": "@fixture-user has applied to work on this issue", "createdAt": "2026-12-03T00:00:00Z"}
                ]}},
                "i2": {"comments": {"pageInfo": {"hasNextPage": false}, "nodes": [
                    {"author": {"login": LOGIN}, "body": "just a question"}
                ]}},
                "i3": {"comments": {"pageInfo": {"hasNextPage": true}, "nodes": []}},
            },
            "r1": {"i4": null},
        }, "errors": [{"type": "NOT_FOUND", "path": ["r1", "i4"], "message": "Could not resolve"}]});
        let (client, posted) = scripted(
            2,
            Some("fixture-token"),
            vec![("https://api.github.com/graphql", 200, None, data)],
        );
        let issues: Vec<(String, u64)> = vec![
            ("o/r".into(), 1),
            ("o/r".into(), 2),
            ("O/R".into(), 3),
            ("x/y".into(), 4),
        ];
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Default, now())
            .unwrap();
        assert_eq!(
            batch.results,
            [
                CommentCheck::Applied("2026-12-03T00:00:00Z".parse().unwrap()),
                CommentCheck::NotApplied,
                CommentCheck::Unknown,
                CommentCheck::NotApplied,
            ]
        );
        // #3 has more comments than one page holds, so it stays unknown and
        // the batch is incomplete.
        assert!(batch.partial, "{:?}", batch.warnings);
        assert_eq!(client.gateway.metrics().requests, 1);
        let body = &posted.lock().unwrap()[0];
        assert_eq!(
            body["variables"],
            json!({"o0": "o", "n0": "r", "o1": "x", "n1": "y"})
        );
        assert!(!body["query"].as_str().unwrap().contains("o/r"));

        // The answers are cached; the unknown one would be read again.
        let (offline, _) = scripted(1, None, vec![]);
        let again = offline
            .comments(&store, LOGIN, &issues, Freshness::Offline, now())
            .unwrap();
        assert_eq!(again.results[..2], batch.results[..2]);
        assert_eq!(again.results[2], CommentCheck::Unknown);
        assert!(again.partial);
    }

    #[test]
    fn direct_comment_reads_keep_the_in_window_reapplication_across_pages_and_cache_hits() {
        let first: DateTime<Utc> = "2026-11-20T00:00:00Z".parse().unwrap();
        let again: DateTime<Utc> = "2026-12-03T00:00:00Z".parse().unwrap();
        let window = Some(Window {
            since: "2026-12-01T00:00:00Z".parse().unwrap(),
            until: Some(now()),
        });
        let issues = vec![("o/r".to_owned(), 1)];
        for token in [None, Some("fixture-token")] {
            let store = Store::memory().unwrap();
            // An older build only saved the first-ever application date.
            cache_comment_check(&store, LOGIN, "o/r", 1, Some(first), now()).unwrap();
            let (offline, _) = scripted(0, token, vec![]);
            let cached = offline
                .comments_in_window(&store, LOGIN, &issues, Freshness::Offline, now(), window)
                .unwrap();
            assert_eq!(cached.results, [CommentCheck::Unknown]);
            assert!(cached.partial);
            let responses = if token.is_some() {
                let nodes: Vec<_> = [first, again]
                    .into_iter()
                    .map(|at| {
                        json!({
                            "author":{"login":LOGIN},"createdAt":at,"body":APPLIED_PHRASE
                        })
                    })
                    .collect();
                vec![(
                    "https://api.github.com/graphql",
                    200,
                    None,
                    json!({"data":{"r0":{"i1":{
                        "comments":{"nodes":nodes,"pageInfo":{"hasNextPage":false}}
                    }}}}),
                )]
            } else {
                let body =
                    |at| json!([{"user":{"login":LOGIN},"created_at":at,"body":APPLIED_PHRASE}]);
                vec![
                    (
                        "https://api.github.com/repos/o/r/issues/1/comments?per_page=100",
                        200,
                        Some(
                            r#"<https://api.github.com/repos/o/r/issues/1/comments?page=2>; rel="next""#,
                        ),
                        body(first),
                    ),
                    (
                        "https://api.github.com/repos/o/r/issues/1/comments?page=2",
                        200,
                        None,
                        body(again),
                    ),
                ]
            };
            let (client, _) = scripted(2, token, responses);
            let read = client
                .comments_in_window(&store, LOGIN, &issues, Freshness::Default, now(), window)
                .unwrap();
            assert_eq!(read.results, [CommentCheck::Applied(again)]);
            assert!(!read.partial);
            let cached = offline
                .comments_in_window(&store, LOGIN, &issues, Freshness::Offline, now(), window)
                .unwrap();
            assert_eq!(cached.results, read.results);
            assert!(!cached.partial);
            assert_eq!(
                offline
                    .comments(&store, LOGIN, &issues, Freshness::Offline, now())
                    .unwrap()
                    .results,
                [CommentCheck::Applied(first)]
            );
        }
    }

    #[test]
    fn a_check_that_found_no_application_expires_after_the_ttl() {
        let store = Store::memory().unwrap();
        let checked = now() - chrono::TimeDelta::hours(2);
        cache_comment_check(&store, LOGIN, "o/r", 1, None, checked).unwrap();
        cache_comment_check(&store, LOGIN, "o/r", 2, Some(checked), checked).unwrap();
        cache_comment_check(&store, LOGIN, "o/r", 3, None, now()).unwrap();
        let issues: Vec<(String, u64)> =
            vec![("o/r".into(), 1), ("o/r".into(), 2), ("o/r".into(), 3)];
        let (client, _) = scripted(0, None, vec![]);
        // Offline the old negative read is unknown; the found application
        // and the recent negative read still hold.
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Offline, now())
            .unwrap();
        assert_eq!(
            batch.results,
            [
                CommentCheck::Unknown,
                CommentCheck::Applied(checked),
                CommentCheck::NotApplied
            ]
        );
        assert!(batch.partial);
        assert!(
            batch
                .warnings
                .iter()
                .any(|w| w.contains("older than github_ttl")),
            "{:?}",
            batch.warnings
        );
        assert!(!client.trusts_negative(checked, Freshness::Offline, now()));
        assert!(client.trusts_negative(now(), Freshness::Offline, now()));
        assert!(client.trusts_negative(now(), Freshness::Default, now()));
        assert!(!client.trusts_negative(now(), Freshness::Fresh, now()));
        assert_eq!(
            cached_comment_check(&store, LOGIN, "O/R", 1).unwrap(),
            Some((CommentCheck::NotApplied, checked))
        );
        // Online the old negative read is read again (here the budget is
        // spent, so it stays unknown); the recent one is not.
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Default, now())
            .unwrap();
        assert_eq!(batch.results[0], CommentCheck::Unknown);
        assert_eq!(batch.results[2], CommentCheck::NotApplied);
        assert_eq!(client.gateway.metrics().requests, 0);
    }

    #[test]
    fn without_a_token_comments_are_read_over_rest_until_the_budget_ends() {
        let store = Store::memory().unwrap();
        let (client, _) = scripted(
            1,
            None,
            vec![(
                "https://api.github.com/repos/o/r/issues/1/comments?per_page=100",
                200,
                None,
                json!([{"user": {"login": LOGIN}, "body": "@fixture-user has applied to work on this issue", "created_at": "2026-12-03T00:00:00Z"}]),
            )],
        );
        let issues: Vec<(String, u64)> = vec![("o/r".into(), 1), ("o/r".into(), 2)];
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Default, now())
            .unwrap();
        assert!(matches!(batch.results[0], CommentCheck::Applied(_)));
        assert_eq!(batch.results[1], CommentCheck::Unknown);
        assert!(batch.partial);
        assert!(
            batch.warnings.iter().any(|warning| warning == BUDGET),
            "{:?}",
            batch.warnings
        );
    }

    #[test]
    fn a_graphql_comment_page_without_an_application_but_with_more_pages_is_partial() {
        let store = Store::memory().unwrap();
        let data = json!({"data": {"r0": {
            "i1": {"comments": {"pageInfo": {"hasNextPage": true}, "nodes": [
                {"author": {"login": "someone-else"}, "body": "@someone-else has applied to work on this issue", "createdAt": "2026-12-03T00:00:00Z"}
            ]}},
        }}});
        let (client, _) = scripted(
            1,
            Some("fixture-token"),
            vec![("https://api.github.com/graphql", 200, None, data)],
        );
        let issues: Vec<(String, u64)> = vec![("o/r".into(), 1)];
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Default, now())
            .unwrap();
        assert_eq!(batch.results, [CommentCheck::Unknown]);
        assert!(batch.partial, "{:?}", batch.warnings);
        assert!(
            batch
                .warnings
                .iter()
                .any(|w| w.contains("has more than 100 comments")),
            "{:?}",
            batch.warnings
        );
        // An unknown answer is not cached.
        assert_eq!(cached_comment_check(&store, LOGIN, "o/r", 1).unwrap(), None);
    }

    #[test]
    fn rest_comments_past_the_page_limit_without_an_application_are_partial() {
        let store = Store::memory().unwrap();
        let other = json!([{"user": {"login": "someone-else"}, "body": "hello", "created_at": "2026-12-03T00:00:00Z"}]);
        let page = [
            Some(
                r#"<https://api.github.com/repos/o/r/issues/1/comments?per_page=100&page=2>; rel="next""#,
            ),
            Some(
                r#"<https://api.github.com/repos/o/r/issues/1/comments?per_page=100&page=3>; rel="next""#,
            ),
            Some(
                r#"<https://api.github.com/repos/o/r/issues/1/comments?per_page=100&page=4>; rel="next""#,
            ),
        ];
        let (client, _) = scripted(
            10,
            None,
            vec![
                (
                    "https://api.github.com/repos/o/r/issues/1/comments?per_page=100",
                    200,
                    page[0],
                    other.clone(),
                ),
                (
                    "https://api.github.com/repos/o/r/issues/1/comments?per_page=100&page=2",
                    200,
                    page[1],
                    other.clone(),
                ),
                (
                    "https://api.github.com/repos/o/r/issues/1/comments?per_page=100&page=3",
                    200,
                    page[2],
                    other,
                ),
            ],
        );
        let issues: Vec<(String, u64)> = vec![("o/r".into(), 1)];
        let batch = client
            .comments(&store, LOGIN, &issues, Freshness::Default, now())
            .unwrap();
        assert_eq!(batch.results, [CommentCheck::Unknown]);
        assert!(batch.partial, "{:?}", batch.warnings);
        assert!(
            batch
                .warnings
                .iter()
                .any(|w| w.contains("has more than 300 comments")),
            "{:?}",
            batch.warnings
        );
        assert_eq!(client.gateway.metrics().requests, 3);
        assert_eq!(cached_comment_check(&store, LOGIN, "o/r", 1).unwrap(), None);
    }
}
