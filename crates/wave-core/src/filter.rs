use crate::{rollup::weighted_points, source::RemoteQuery};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bounds {
    pub min: Option<u32>,
    pub max: Option<u32>,
}

impl Bounds {
    fn contains<T: From<u32> + PartialOrd>(self, value: T) -> bool {
        self.min.is_none_or(|min| value >= T::from(min))
            && self.max.is_none_or(|max| value <= T::from(max))
    }

    fn contains_points(self, issue: &Value) -> bool {
        if let Some(value) = issue["points"].as_u64() {
            return self.contains(value);
        }
        // Compare fractional scores before any rounding for display or rollups.
        points(issue).is_some_and(|value| value >= 0.0 && self.contains(value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filter {
    pub state: Option<String>,
    pub pending: Option<Bounds>,
    pub never_applied: Option<bool>,
    pub assigned: Option<bool>,
    pub has_pr: Option<bool>,
    pub points: Option<Bounds>,
    pub repos: Vec<String>,
    pub labels: Vec<String>,
    pub search: Option<String>,
    /// Maximum age of an issue's update, in seconds.
    pub updated_since: Option<u64>,
    /// Leave out issues the GitHub user applied to through Drips Wave
    /// (`issues --exclude-applied`, see [`crate::applied`]). It is applied
    /// locally after listing and never narrows the Wave query or its cache
    /// scope. Omitted when false, so older presets and discovery names keep
    /// their form.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_applied: bool,
    /// Maximum distinct visible GitHub applicants. The CLI applies this
    /// after GitHub verification; only discovery identity uses it in core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_applicants: Option<u64>,
    /// Resolved locally so `current` and the corresponding number share a
    /// discovery queue, separate from other waves and all-history queries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applicants_wave: Option<crate::applications::ApplicantWave>,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            state: Some("open".into()),
            pending: None,
            never_applied: None,
            assigned: None,
            has_pr: None,
            points: None,
            repos: Vec::new(),
            labels: Vec::new(),
            search: None,
            updated_since: None,
            exclude_applied: false,
            max_applicants: None,
            applicants_wave: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    #[default]
    Updated,
    Created,
    Points,
    Weighted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Passthrough,
    ScopedSync,
}

/// What the next listing run would fetch for its scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NextSync {
    /// The cache answers without listing requests.
    #[serde(rename = "none")]
    Cached,
    /// A passthrough listing fetches result pages.
    Pages,
    /// An unfinished scope sync continues from its cursor.
    Resume,
    /// Every page of the scope, after a probe unless a recent one is stored.
    Full,
    /// Recently updated pages only.
    Incremental,
}

/// Where the size of a scope's full sync is known from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateBasis {
    /// This scope's size probe, stored within the listing TTL and not yet
    /// used: the next full sync will not send another.
    Probe,
    /// The probe of this scope's last full sync, or one that has expired.
    Scope,
    /// The total a page listing of the same remote query recorded.
    Listing,
    /// The total of a broader cached scope: the real size is at most this.
    UpperBound,
}

/// How firm a request forecast is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Bound {
    Exact,
    About,
    AtMost,
    AtLeast,
    Unknown,
}

/// The requests the next run of the explained command is expected to make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NextRun {
    /// Every Wave request of the run; `None` when the size is unknown.
    pub requests: Option<u64>,
    /// How `requests` relates to the real count.
    pub bound: Bound,
    /// Fetching a missing or stale program record.
    pub program: u64,
    /// One schedule read when a wave selector needs a refresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<u64>,
    /// Resolving a single `--repo` to its Wave UUID; rarely more than one.
    pub repo_lookup: u64,
    /// The `limit=1` size probe before a full sync, unless a recent one is stored.
    pub probe: u64,
    /// Listing pages; `None` when the size is unknown.
    pub pages: Option<u64>,
    /// With `--github`: the GitHub requests of the run, which `requests`
    /// leaves out. They draw on the same request budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github: Option<GitHubCost>,
}

/// The GitHub requests a `--github` run is expected to make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GitHubCost {
    /// `None` when the issues to check are not known yet.
    pub requests: Option<u64>,
    /// How `requests` relates to the real count. Statuses cached meanwhile
    /// and a page that fills early make the run cheaper.
    pub bound: Bound,
    /// Issues the check covers; `None` when the scope is not cached.
    pub issues: Option<u64>,
    /// Those whose GitHub status is cached within the GitHub TTL.
    pub cached: u64,
    /// A token is available, so one request checks `batch_size` issues.
    /// Without one, the estimate assumes two REST requests per issue.
    pub authenticated: bool,
    pub batch_size: u64,
}

/// What an explain itself fetched to measure a scope of unknown size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Measured {
    /// Requests spent, as counted in the run's request metrics, including
    /// any that failed.
    pub requests: u64,
    /// The uncached program record was fetched and stored.
    pub program: bool,
    /// Whether an applicant window required fetching the schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<bool>,
    /// Repository-search requests sent to resolve `--repo` to its UUID.
    pub repo_lookup: u64,
    /// The `limit=1` size probe was answered and stored.
    pub probe: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub mode: Mode,
    pub remote: RemoteQuery,
    /// Filters the remote query cannot express; applied to cached rows.
    pub local: LocalFilter,
    /// The page requests of a full sync of this scope, or of an uncached
    /// passthrough listing. It is a size, not the cost of the next run: see
    /// `next_run`.
    pub estimated_requests: Option<u64>,
    /// The listing returns every match instead of one page.
    pub all: bool,
    /// The request budget for one run.
    pub max_requests: u64,
    /// Explain only: the scope has cached rows to serve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached: Option<bool>,
    /// Explain only: the cached scope is complete and within the listing TTL,
    /// so a run with default freshness makes no listing requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh: Option<bool>,
    /// Explain only: what this run would fetch for the scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_sync: Option<NextSync>,
    /// Explain only, for a full sync: the requests left for listing pages
    /// after any program refresh, `--repo` lookup, and a probe still to send.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_budget: Option<u64>,
    /// Explain only: where a scoped sync's `estimated_requests` comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_basis: Option<EstimateBasis>,
    /// Explain only: the issue total behind a scoped sync's estimate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_issues: Option<u64>,
    /// Explain only: what this explain fetched to measure the scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured: Option<Measured>,
    /// Explain only: the requests the next run would make.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run: Option<NextRun>,
    /// Explain only: a `--max-requests` that lets the next run finish its
    /// sync, when the current budget does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_max_requests: Option<u64>,
    /// Explain only: the budget the next run raises itself to for a first
    /// full sync that does not fit the default one (no `--max-requests`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_max_requests: Option<u64>,
}

/// The filter fields that are matched only against the local cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalFilter {
    /// Predicates rechecked locally when reading a wider cached scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_pr: Option<bool>,
    /// Case-insensitive title substring, evaluated on the full listing rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    pub pending: Option<Bounds>,
    pub assigned: Option<bool>,
    pub points: Option<Bounds>,
    pub repos: Vec<String>,
    pub labels: Vec<String>,
    /// Maximum age of an issue's update, in seconds.
    pub updated_since: Option<u64>,
}

impl Filter {
    pub(crate) fn plan(
        &self,
        program_id: String,
        repo_id: Option<String>,
        sort: Sort,
        forced_scope: bool,
    ) -> Plan {
        let mode = if forced_scope
            || (self.search.is_some() && !self.repos.is_empty())
            || sort != Sort::Updated
            || self.pending.is_some()
            || self.assigned.is_some()
            || self.points.is_some()
            || !self.labels.is_empty()
            || self.updated_since.is_some()
            || (!self.repos.is_empty() && repo_id.is_none())
        {
            Mode::ScopedSync
        } else {
            Mode::Passthrough
        };
        Plan {
            mode,
            remote: RemoteQuery {
                program_id,
                state: self.constrained_state().map(str::to_ascii_lowercase),
                has_applications: self.never_applied.map(|never| !never),
                has_pr: self.has_pr,
                // Wave's predicate ignores GitHub assignees, so only the
                // unassigned side narrows safely; `local` keeps the exact check.
                assigned_applicant: (self.assigned == Some(false)).then_some(false),
                // Wave keyword search can omit arbitrary title substrings.
                search: None,
                repo_id,
                sort_by: Some("updatedAt".into()),
                sort_order: Some("desc".into()),
                limit: 100,
            },
            local: LocalFilter {
                state: None,
                has_pr: None,
                search: self.search.clone(),
                pending: self.pending,
                assigned: self.assigned,
                points: self.points,
                repos: self.repos.clone(),
                labels: self.labels.clone(),
                updated_since: self.updated_since,
            },
            estimated_requests: None,
            all: false,
            max_requests: 0,
            cached: None,
            fresh: None,
            next_sync: None,
            page_budget: None,
            estimate_basis: None,
            estimated_issues: None,
            measured: None,
            next_run: None,
            suggested_max_requests: None,
            auto_max_requests: None,
        }
    }

    pub(crate) fn normalized(&self) -> Self {
        let mut filter = self.clone();
        filter.state = self.constrained_state().map(str::to_ascii_lowercase);
        filter.repos = self
            .repos
            .iter()
            .map(|repo| repo.to_ascii_lowercase())
            .collect();
        filter.labels = self
            .labels
            .iter()
            .map(|label| label.to_lowercase())
            .collect();
        filter.repos.sort_unstable();
        filter.repos.dedup();
        filter.labels.sort_unstable();
        filter.labels.dedup();
        filter
    }

    /// Open issues requested without an assignee or a PR, and neither opposite.
    pub fn asks_for_availability(&self) -> bool {
        self.constrained_state()
            .is_some_and(|state| state.eq_ignore_ascii_case("open"))
            && self.has_pr != Some(true)
            && self.assigned != Some(true)
            && (self.has_pr == Some(false) || self.assigned == Some(false))
    }

    pub(crate) fn matches_repo(&self, issue: &Value, repo_id: Option<&str>) -> bool {
        self.repos.is_empty()
            || repo_id.is_some_and(|id| {
                issue["repo"]["id"]
                    .as_str()
                    .or_else(|| issue["repoId"].as_str())
                    == Some(id)
            })
            || repo_name(issue).is_some_and(|name| {
                self.repos
                    .iter()
                    .any(|repo| repo.eq_ignore_ascii_case(name))
            })
    }

    /// Whether `issue` passes every local check. With `wave_pr`, the row comes
    /// from a listing built with this filter's PR predicate: Wave then counts
    /// it as having a PR even where it shows no link. A visible link still
    /// contradicts a no-PR listing, which may be older than the row.
    pub(crate) fn matches(
        &self,
        issue: &Value,
        wave_pr: bool,
        now: DateTime<Utc>,
        repo_id: Option<&str>,
    ) -> bool {
        let state = issue["state"].as_str();
        let pending = issue["pendingApplicationsCount"].as_u64();
        let label_rows = issue["labels"].as_array();
        self.constrained_state()
            .is_none_or(|value| state.is_some_and(|state| state.eq_ignore_ascii_case(value)))
            // Broad incremental pages and shared caches can include completed
            // work even when the GitHub mirror is open and unassigned.
            && !(self.asks_for_availability() && wave_completed(issue))
            && self
                .pending
                .is_none_or(|range| pending.is_some_and(|value| range.contains(value)))
            && self.points.is_none_or(|range| range.contains_points(issue))
            && self
                .assigned
                .is_none_or(|expected| assigned(issue) == Some(expected))
            && self
                .has_pr
                .is_none_or(|expected| {
                    has_pr(issue) == Some(expected)
                        || (expected && wave_pr && issue["hasPr"] != false)
                })
            && self.never_applied.is_none_or(|never| {
                // A scope filtered by hasApplications supplies evidence when the
                // payload has no explicit application history.
                has_applications(issue).is_none_or(|actual| actual != never)
            })
            && self.matches_repo(issue, repo_id)
            && self.labels.iter().all(|wanted| {
                label_rows.is_some_and(|labels| {
                    labels.iter().any(|label| {
                        label
                            .as_str()
                            .or_else(|| label["name"].as_str())
                            .is_some_and(|name| name.to_lowercase() == wanted.to_lowercase())
                    })
                })
            })
            && self.search.as_ref().is_none_or(|wanted| {
                issue["title"]
                    .as_str()
                    .is_some_and(|title| title.to_lowercase().contains(&wanted.to_lowercase()))
            })
            && self.updated_since.is_none_or(|seconds| {
                let cutoff = i64::try_from(seconds)
                    .ok()
                    .and_then(Duration::try_seconds)
                    .and_then(|age| now.checked_sub_signed(age));
                issue_time(issue, "updatedAt")
                    .is_some_and(|updated| cutoff.is_none_or(|cutoff| updated >= cutoff))
            })
    }

    fn constrained_state(&self) -> Option<&str> {
        self.state
            .as_deref()
            .filter(|state| !state.eq_ignore_ascii_case("all"))
    }
}

impl Sort {
    /// Orders issues by the sort key, descending, with a deterministic
    /// tie-break chain: the other timestamp (newest first), then repository
    /// name (case-insensitive), issue number, and Wave ID, ascending. Missing
    /// or unparsable values sort after present ones at every step.
    pub(crate) fn compare(self, left: &Value, right: &Value) -> Ordering {
        let updated = || newest_first(left, right, "updatedAt");
        let created = || newest_first(left, right, "createdAt");
        let primary = match self {
            Self::Updated => updated().then_with(created),
            Self::Created => created().then_with(updated),
            Self::Weighted => weighted_points(right)
                .cmp(&weighted_points(left))
                .then_with(updated)
                .then_with(created),
            Self::Points => present_first(points(left), points(right), |left, right| {
                right.total_cmp(&left)
            })
            .then_with(updated)
            .then_with(created),
        };
        primary
            .then_with(|| {
                present_first(
                    repo_name(left).map(str::to_lowercase),
                    repo_name(right).map(str::to_lowercase),
                    |left, right| left.cmp(&right),
                )
            })
            .then_with(|| {
                present_first(
                    github_issue_number(left),
                    github_issue_number(right),
                    |left, right| left.cmp(&right),
                )
            })
            .then_with(|| left["id"].as_str().cmp(&right["id"].as_str()))
    }
}

/// Points as a number, including fractional values; null or missing is None.
fn points(issue: &Value) -> Option<f64> {
    issue["points"].as_f64().filter(|points| points.is_finite())
}

/// Newer timestamps first; a missing or unparsable timestamp sorts last.
fn newest_first(left: &Value, right: &Value, field: &str) -> Ordering {
    // `None < Some`, so comparing right to left puts None last.
    issue_time(right, field).cmp(&issue_time(left, field))
}

/// Compares present values with `compare` and puts missing values last.
fn present_first<T>(
    left: Option<T>,
    right: Option<T>,
    compare: impl FnOnce(T, T) -> Ordering,
) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => compare(left, right),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub fn repo_name(issue: &Value) -> Option<&str> {
    issue["repo"]["gitHubRepoFullName"].as_str()
}

pub fn github_issue_number(issue: &Value) -> Option<u64> {
    issue["gitHubIssueNumber"].as_u64()
}

pub(crate) fn issue_time(issue: &Value, field: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(issue[field].as_str()?)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

/// Positive Wave evidence only. A zero award counts, but a listed point
/// value, applicants or malformed completion fields prove nothing.
pub fn wave_completed(issue: &Value) -> bool {
    let resolved = &issue["resolvedInWave"];
    issue["pointsEarned"].is_number()
        || issue_time(issue, "completedAt").is_some()
        || resolved == true
        || resolved.as_u64().is_some_and(|n| n > 0)
        || resolved["waveNumber"].as_u64().is_some_and(|n| n > 0)
        || resolved["id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty())
}

pub fn assigned(issue: &Value) -> Option<bool> {
    let applicant = issue.get("assignedApplicant").map(is_present);
    let assignees = issue.get("assignees").map(is_present);
    match (applicant, assignees) {
        (None, None) => None,
        _ => Some(applicant.unwrap_or_default() || assignees.unwrap_or_default()),
    }
}

/// Set to `true` on a listed `--has-pr` issue that shows no PR link: Wave
/// itself counts it as having a PR.
pub const WAVE_HAS_PR_FIELD: &str = "dwave_has_pr";

pub fn has_pr(issue: &Value) -> Option<bool> {
    issue
        .get("hasPr")
        .and_then(Value::as_bool)
        .or_else(|| issue.get("prLink").map(is_present))
}

fn has_applications(issue: &Value) -> Option<bool> {
    issue["hasApplications"]
        .as_bool()
        .or_else(|| issue["applicationsCount"].as_u64().map(|number| number > 0))
        .or_else(|| {
            issue["applications"]
                .as_array()
                .map(|applications| !applications.is_empty())
        })
        .or_else(|| (issue["pendingApplicationsCount"].as_u64()? > 0).then_some(true))
        .or_else(|| {
            issue
                .get("assignedApplicant")
                .filter(|value| is_present(value))
                .map(|_| true)
        })
}

pub(crate) fn is_present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.trim().is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        Value::Number(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn issue(id: &str, points: Value, updated: &str, created: &str) -> Value {
        json!({
            "id": id,
            "points": points,
            "updatedAt": updated,
            "createdAt": created,
            "repo": { "gitHubRepoFullName": "org/repo" },
            "gitHubIssueNumber": 1,
        })
    }

    fn order(sort: Sort, mut issues: Vec<Value>) -> Vec<String> {
        issues.sort_by(|left, right| sort.compare(left, right));
        issues
            .iter()
            .map(|issue| issue["id"].as_str().unwrap().to_owned())
            .collect()
    }

    const OLD: &str = "2026-01-01T00:00:00Z";
    const MID: &str = "2026-02-01T00:00:00Z";
    const NEW: &str = "2026-03-01T00:00:00Z";

    #[test]
    fn points_sort_orders_fractional_values_numerically_and_missing_last() {
        let mut missing = issue("missing", Value::Null, OLD, OLD);
        missing.as_object_mut().unwrap().remove("points");
        let issues = vec![
            missing,
            issue("null", Value::Null, NEW, NEW),
            issue("seven", json!(7), OLD, OLD),
            issue("seven-and-a-half", json!(7.5), OLD, OLD),
            issue("hundred", json!(100), OLD, OLD),
            issue("zero", json!(0), OLD, OLD),
        ];
        // The null and missing rows tie on points, so updatedAt decides.
        assert_eq!(
            order(Sort::Points, issues),
            [
                "hundred",
                "seven-and-a-half",
                "seven",
                "zero",
                "null",
                "missing"
            ]
        );
    }

    #[test]
    fn weighted_sort_uses_rounded_products_and_puts_unknowns_after_zero() {
        let mut boosted = issue("boosted", json!(7.6), MID, MID);
        boosted["pointsMultiplier"] = json!(2);
        let mut large = issue("large", json!(u64::MAX), OLD, OLD);
        large["pointsMultiplier"] = json!(4);
        let rows = vec![
            issue("unknown", Value::Null, NEW, NEW),
            issue("zero", json!(0), OLD, OLD),
            issue("newer", json!(15), NEW, MID),
            boosted,
            large,
        ];
        assert_eq!(
            order(Sort::Weighted, rows),
            ["large", "newer", "boosted", "zero", "unknown"]
        );
    }

    #[test]
    fn points_ties_break_by_updated_then_created_then_repo_number_and_id() {
        let mut other_repo = issue("other-repo", json!(5), MID, MID);
        other_repo["repo"]["gitHubRepoFullName"] = json!("Alpha/repo");
        let mut later_number = issue("later-number", json!(5), MID, MID);
        later_number["gitHubIssueNumber"] = json!(9);
        let mut no_repo = issue("no-repo", json!(5), MID, MID);
        no_repo.as_object_mut().unwrap().remove("repo");
        let issues = vec![
            no_repo,
            issue("b-id", json!(5), MID, MID),
            later_number,
            issue("a-id", json!(5), MID, MID),
            other_repo,
            issue("older-created", json!(5), MID, OLD),
            issue("newer-updated", json!(5), NEW, OLD),
            issue("more-points", json!(6), OLD, OLD),
        ];
        assert_eq!(
            order(Sort::Points, issues),
            [
                "more-points",
                "newer-updated",
                // Same points and updatedAt: newer createdAt first.
                "other-repo", // "alpha/repo" sorts before "org/repo"
                "a-id",
                "b-id",
                "later-number",
                "no-repo",
                "older-created",
            ]
        );
    }

    #[test]
    fn updated_sort_breaks_ties_by_created_then_repo_number_and_id() {
        let mut other_repo = issue("other-repo", json!(1), MID, MID);
        other_repo["repo"]["gitHubRepoFullName"] = json!("zed/repo");
        let mut unparsable = issue("unparsable", json!(1), NEW, NEW);
        unparsable["updatedAt"] = json!("yesterday");
        let issues = vec![
            unparsable,
            other_repo,
            issue("b", json!(900), MID, MID),
            issue("a", json!(1), MID, MID),
            issue("old-created", json!(1), MID, OLD),
            issue("new", json!(1), NEW, OLD),
        ];
        assert_eq!(
            order(Sort::Updated, issues),
            ["new", "a", "b", "other-repo", "old-created", "unparsable"]
        );
    }

    #[test]
    fn created_sort_breaks_ties_by_updated_then_repo_number_and_id() {
        let mut later_number = issue("later-number", json!(1), MID, MID);
        later_number["gitHubIssueNumber"] = json!(2);
        let issues = vec![
            later_number,
            issue("b", json!(1), MID, MID),
            issue("a", json!(1), MID, MID),
            issue("old-updated", json!(1), OLD, MID),
            issue("new", json!(1), OLD, NEW),
            issue("no-created", json!(1), NEW, ""),
        ];
        assert_eq!(
            order(Sort::Created, issues),
            ["new", "a", "b", "later-number", "old-updated", "no-created"]
        );
    }

    #[test]
    fn timestamps_compare_as_instants_across_offsets_and_precision() {
        let issues = vec![
            // 10:00Z expressed with an offset is later than 09:30Z.
            issue("offset", json!(1), "2026-02-01T12:00:00+02:00", OLD),
            issue("fraction", json!(1), "2026-02-01T09:30:00.5Z", OLD),
            issue("plain", json!(1), "2026-02-01T09:30:00Z", OLD),
        ];
        assert_eq!(
            order(Sort::Updated, issues),
            ["offset", "fraction", "plain"]
        );
    }
}
