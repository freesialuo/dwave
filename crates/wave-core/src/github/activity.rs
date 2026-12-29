//! Assignment history for the verified issues of one repository and wave.
//! This projection is separate from issue status: a current assignee does
//! not establish a date, and ordinary status checks need no extra fields.

use std::ops::Range;

use super::*;
use crate::gateway::Fetched;

mod timeline;
pub use timeline::{
    ApplicationTimeline, ApplicationTimelineBatch, ApplicationTimelineEvent, VisibleApplication,
};
use timeline::{TimelineEvidence, TimelineProjection};

/// Triage queries GitHub may fail in a row before the check stops. One bad
/// issue in a full batch never causes that many.
const MAX_FAILED_QUERIES: usize = 8;
/// Answers at a reduced batch size before triage tries twice that size.
const ANSWERS_BEFORE_GROWTH: usize = 8;

#[derive(Default, Debug, Serialize)]
pub struct ActivitySummary {
    pub verified_issues: usize,
    pub observed_issues: usize,
    pub cached_issues: usize,
    pub complete_issues: usize,
    pub timelines_complete: usize,
    pub comments_complete: usize,
    /// Counts are distinct issues and may overlap.
    pub assigned_issues: usize,
    pub unassigned_issues: usize,
    pub reassigned_issues: usize,
    pub carryover_issues: usize,
    pub last_assignment_at: Option<DateTime<Utc>>,
    pub timing_samples: usize,
    pub median_seconds: Option<f64>,
    pub oldest_observation_at: Option<DateTime<Utc>>,
    pub observed_at: Option<DateTime<Utc>>,
    pub requests: u32,
}

#[derive(Default, Debug)]
pub struct ActivityBatch {
    pub summary: ActivitySummary,
    pub partial: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AssignmentKind {
    Assigned,
    Unassigned,
}

#[derive(Deserialize, Serialize)]
struct Event {
    at: DateTime<Utc>,
    kind: AssignmentKind,
    login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
}

/// Keep timestamps, not comment text. Wave filtering happens at read time
/// because the same GitHub issue can be listed again in another wave.
#[derive(Deserialize, Serialize)]
pub(crate) struct History {
    events: Vec<Event>,
    events_truncated: bool,
    applications: Vec<DateTime<Utc>>,
    applications_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeline_evidence: Option<TimelineEvidence>,
    // Only triage requests this projection. A legacy activity record can
    // still answer the historical part of an offline triage report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<triage::Snapshot>,
    // Set when a plain refresh kept a snapshot older than the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_at: Option<DateTime<Utc>>,
}

impl History {
    fn parse(repo: &str, number: u64, node: &Value) -> Option<Self> {
        let timeline = &node["timelineItems"];
        let comments = &node["comments"];
        let incomplete = |connection: &Value| connection["pageInfo"]["hasPreviousPage"] != false;
        let mut events_truncated = incomplete(timeline);
        let mut events = Vec::new();
        for event in timeline["nodes"].as_array()? {
            let kind = match event["__typename"].as_str() {
                Some("AssignedEvent") => AssignmentKind::Assigned,
                Some("UnassignedEvent") => AssignmentKind::Unassigned,
                _ => {
                    events_truncated = true;
                    continue;
                }
            };
            let Some(at) = event["createdAt"].as_str().and_then(|s| s.parse().ok()) else {
                events_truncated = true;
                continue;
            };
            let login = timeline::login(&event["assignee"]);
            let actor = timeline::login(&event["actor"]);
            events_truncated |= login.is_none();
            events.push(Event {
                at,
                kind,
                login,
                actor,
            });
        }
        // Stable order preserves GitHub's order for events in the same second.
        events.sort_by_key(|event| event.at);

        let mut applications_truncated = incomplete(comments) || !comments["nodes"].is_array();
        let mut applications = Vec::new();
        let mut visible = Vec::new();
        for node in comments["nodes"].as_array().into_iter().flatten() {
            let Some(comment) = graphql_comment(node) else {
                applications_truncated = true;
                continue;
            };
            if let Some(login) = applications::applicant(&comment) {
                match comment.created_at {
                    Some(at) => {
                        applications.push(at);
                        visible.push(VisibleApplication {
                            login: login.to_ascii_lowercase(),
                            at,
                            url: timeline::comment_url(repo, number, &node["url"]),
                        });
                    }
                    None => applications_truncated = true,
                }
            } else if applications::unidentified_applicant(&comment) {
                applications_truncated = true;
            }
        }
        Some(Self {
            events,
            events_truncated,
            applications,
            applications_truncated,
            timeline_evidence: Some(TimelineEvidence::parse(node, visible)),
            snapshot: triage::Snapshot::parse(repo, node),
            snapshot_at: None,
        })
    }

    /// One timing sample per issue. Later reassignments do not make the
    /// initial response slower, and an application after the first assignment
    /// cannot be paired with a different assignment to manufacture a sample.
    fn observe(
        &self,
        window: &Range<DateTime<Utc>>,
        at: DateTime<Utc>,
        summary: &mut ActivitySummary,
    ) -> (Option<i64>, triage::Observation) {
        summary.observed_issues += 1;
        summary.observed_at = summary.observed_at.max(Some(at));
        summary.oldest_observation_at =
            Some(summary.oldest_observation_at.map_or(at, |old| old.min(at)));
        summary.timelines_complete += usize::from(!self.events_truncated);
        summary.comments_complete += usize::from(!self.applications_truncated);

        let mut active = BTreeSet::new();
        let mut first = None;
        let mut revoked = false;
        let mut reassigned = false;
        for event in &self.events {
            if event.at > at || event.at >= window.end {
                break;
            }
            if event.at < window.start {
                if let Some(login) = &event.login {
                    match event.kind {
                        AssignmentKind::Assigned => {
                            active.insert(login);
                        }
                        AssignmentKind::Unassigned => {
                            active.remove(login);
                        }
                    }
                }
                continue;
            }
            match event.kind {
                AssignmentKind::Assigned => {
                    first.get_or_insert(event.at);
                    summary.last_assignment_at = summary.last_assignment_at.max(Some(event.at));
                    reassigned |= revoked;
                }
                AssignmentKind::Unassigned => revoked = true,
            }
        }
        summary.assigned_issues += usize::from(first.is_some());
        summary.unassigned_issues += usize::from(revoked);
        summary.reassigned_issues += usize::from(reassigned);
        summary.carryover_issues += usize::from(!self.events_truncated && !active.is_empty());

        let applied = self
            .applications
            .iter()
            .filter(|date| window.contains(date) && **date <= at)
            .min()
            .copied();
        let complete = !self.events_truncated && !self.applications_truncated;
        summary.complete_issues += usize::from(complete);
        let sample = first
            .zip(applied)
            .filter(|(assigned, applied)| complete && applied <= assigned)
            .map(|(assigned, applied)| (assigned - applied).num_seconds());
        let confirmed = |value| (!self.events_truncated || value).then_some(value);
        (
            sample,
            triage::Observation {
                observed_at: at,
                carryover: (!self.events_truncated).then_some(!active.is_empty()),
                revoked: confirmed(revoked),
                reassigned: confirmed(reassigned),
                first_assignment_at: first,
                first_application_at: applied,
                prior: self.applications.iter().any(|date| *date < window.start),
                later: self
                    .applications
                    .iter()
                    .any(|date| *date >= window.end && *date <= at),
                comments_complete: !self.applications_truncated,
                timeline_complete: !self.events_truncated,
                snapshot: self.snapshot.clone(),
            },
        )
    }
}

fn activity_key(repo: &str, number: u64) -> Result<String> {
    ensure!(
        (1..=i32::MAX as u64).contains(&number),
        "invalid GitHub issue number"
    );
    Ok(format!("activity:v1:{}#{number}", valid_repo(repo)?))
}

/// The dated application comments from a previous activity/timeline read.
pub(crate) fn cached_applicant_dates(
    store: &Store,
    repo: &str,
    number: u64,
    login: &str,
) -> Result<Option<(crate::applied::CommentDates, DateTime<Utc>)>> {
    let Some(page) = read_cache(store, &activity_key(repo, number)?)? else {
        return Ok(None);
    };
    let history: History = serde_json::from_value(page.body)?;
    let Some(evidence) = history.timeline_evidence else {
        return Ok(None);
    };
    let dates = evidence
        .applications
        .into_iter()
        .filter(|app| app.login.eq_ignore_ascii_case(login) && app.at <= page.fetched_at)
        .map(|app| app.at)
        .collect();
    Ok(Some((
        crate::applied::CommentDates {
            dates,
            complete: !history.applications_truncated,
        },
        page.fetched_at,
    )))
}

/// Cache the assignment timeline and application dates of a GraphQL Issue
/// node with the same coverage rules as a live activity check.
pub fn cache_activity(
    store: &Store,
    repo: &str,
    number: u64,
    node: &Value,
    as_of: DateTime<Utc>,
) -> Result<()> {
    let history =
        History::parse(repo, number, node).context("missing GitHub assignment timeline")?;
    write_history(store, &activity_key(repo, number)?, &history, as_of)
}

fn write_history(store: &Store, key: &str, history: &History, at: DateTime<Utc>) -> Result<()> {
    write_cache(
        store,
        key,
        &CachedPage {
            body: serde_json::to_value(history)?,
            fetched_at: at,
            etag: None,
            next: None,
        },
    )
}

/// The cached triage evidence and the time GitHub showed it, whatever wave
/// the page was read for.
fn saved_snapshot(page: &CachedPage) -> Option<(triage::Snapshot, DateTime<Utc>)> {
    let snapshot: Option<_> = serde_json::from_value(page.body["snapshot"].clone()).ok()?;
    let at: Option<_> = serde_json::from_value(page.body["snapshot_at"].clone()).ok()?;
    Some((snapshot?, at.unwrap_or(page.fetched_at)))
}

/// A batch size learned from failures. For one issue it is half the last
/// batch that failed with it, or 0 once it failed alone.
#[derive(Clone, Copy, Deserialize, Serialize)]
struct Learned {
    limit: usize,
    at: DateTime<Utc>,
}

/// What failed triage queries say about the next ones, saved per repository
/// so that a rerun goes on from there.
#[derive(Default, Deserialize, Serialize)]
struct BatchSizes {
    /// The reduced size that GitHub last answered for any issue.
    #[serde(default)]
    size: Option<Learned>,
    #[serde(default)]
    issues: BTreeMap<u64, Learned>,
    /// The sizes in `issues` when GitHub failed everything. They may say
    /// nothing about the issues: the next answer drops them, and the next
    /// failure puts them back so that reruns still converge.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    suspected: BTreeMap<u64, Learned>,
}

impl BatchSizes {
    /// Only a hint: one that is damaged or from the future is dropped, which
    /// also lets a new one replace it.
    fn load(store: &Store, key: &str, ttl: Duration, now: DateTime<Utc>) -> Result<Self> {
        let page = match read_cache(store, key) {
            Ok(None) => return Ok(Self::default()),
            Ok(Some(page)) if page.fetched_at <= now => page,
            _ => {
                store
                    .conn
                    .execute("DELETE FROM github_cache WHERE url=?1", [key])?;
                return Ok(Self::default());
            }
        };
        let mut sizes: Self = serde_json::from_value(page.body).unwrap_or_default();
        let current = |learned: &mut Learned| {
            learned.limit = learned.limit.min(BATCH_SIZE);
            learned.at <= now && !Freshness::Default.allows_fetch(Some(learned.at), ttl, now)
        };
        sizes.issues.retain(|_, learned| current(learned));
        sizes.suspected.retain(|_, learned| current(learned));
        sizes.size = sizes
            .size
            .and_then(|mut learned| current(&mut learned).then_some(learned));
        Ok(sizes)
    }

    fn save(&self, store: &Store, key: &str, now: DateTime<Utc>) -> Result<()> {
        let page = CachedPage {
            body: serde_json::to_value(self)?,
            fetched_at: now,
            etag: None,
            next: None,
        };
        write_cache(store, key, &page)
    }
}

/// The batch size for the whole run. One bad issue fails only the batches
/// that hold it, so the size drops when batches without a common issue fail
/// in a row: then the query itself is too large.
struct Pace {
    size: usize,
    /// The size to return to while a larger one is on trial.
    proven: Option<usize>,
    answers: usize,
    answers_needed: usize,
    /// The issues of each query that failed since the last answer.
    failed: Vec<Vec<u64>>,
}

impl Pace {
    fn new(size: usize) -> Self {
        Self {
            size,
            proven: None,
            answers: 0,
            answers_needed: ANSWERS_BEFORE_GROWTH,
            failed: Vec::new(),
        }
    }

    fn fail(&mut self, issues: Vec<u64>) {
        let disjoint = |other: &Vec<u64>| !other.iter().any(|number| issues.contains(number));
        if let Some(proven) = self.proven.take() {
            self.size = proven;
            if issues.len() > proven {
                self.answers_needed *= 4;
            }
        } else if self.failed.iter().any(disjoint) {
            self.size = self.size.min(issues.len().div_ceil(2));
        }
        self.answers = 0;
        self.failed.push(issues);
    }

    /// Returns the size known to work, when it is a reduced one.
    fn answer(&mut self, count: usize) -> Option<usize> {
        self.failed.clear();
        // Too small to say anything about the size on trial.
        if let Some(proven) = self.proven.filter(|proven| count <= *proven) {
            return Some(proven);
        }
        let passed = self.proven.take().is_some();
        if self.size == BATCH_SIZE {
            return None;
        }
        let known = self.size;
        self.answers += usize::from(count == self.size);
        if passed || self.answers >= self.answers_needed {
            self.proven = Some(self.size);
            self.size = (self.size * 2).min(BATCH_SIZE);
        }
        Some(known)
    }

    /// GitHub fails small queries as well as large ones.
    fn hopeless(&self) -> bool {
        self.failed.len() >= MAX_FAILED_QUERIES && self.failed.iter().any(|q| q.len() == 1)
    }

    /// The same streak failed at larger sizes, so it is not just a row of
    /// issues already known to fail alone.
    fn outage(&self) -> bool {
        self.hopeless() && self.failed.iter().any(|q| q.len() > 1)
    }
}

/// An issue to ask GitHub about.
struct Pending {
    number: u64,
    key: String,
    saved: Option<(triage::Snapshot, DateTime<Utc>)>,
    learned: Option<Learned>,
    tried: bool,
}

impl Pending {
    fn limit(&self) -> usize {
        self.learned.map_or(BATCH_SIZE, |learned| learned.limit)
    }
}

/// Why GitHub gave up on a query that a smaller one could still answer: a
/// server error, or a failed execution that names no cause or a resource
/// limit. Refusals, rate limits and missing repositories stay final.
fn overloaded(response: &Result<Fetched<Value>>) -> Option<String> {
    let body = match response {
        Ok(response) => response.body.as_ref()?,
        Err(error) => {
            return error
                .downcast_ref::<HttpStatus>()
                .filter(|e| (500..=599).contains(&e.status) && e.retry_after.is_none())
                .map(|e| format!("HTTP {}", e.status))
        }
    };
    let errors = body["errors"].as_array()?;
    if errors.iter().any(rate_limited) {
        return None;
    }
    errors
        .iter()
        .find(|error| match error["type"].as_str() {
            // The path only names the field that crossed the limit.
            Some("RESOURCE_LIMITS_EXCEEDED" | "MAX_NODE_LIMIT_EXCEEDED") => true,
            Some(_) => false,
            None => query_failed(error),
        })
        .map(error_message)
}

fn rate_limited(error: &Value) -> bool {
    error["type"] == "RATE_LIMITED"
        || error["message"]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("rate limit"))
}

/// The error concerns the whole query instead of one issue.
fn query_failed(error: &Value) -> bool {
    error["path"].as_array().is_none_or(|path| path.len() < 2)
}

fn fields(triage: bool) -> String {
    let actors = "actor{login} assignee{...on Actor{login}}";
    let assignments = format!(
        "timelineItems(last:{TIMELINE_EVENTS},itemTypes:[ASSIGNED_EVENT,UNASSIGNED_EVENT]){{pageInfo{{hasPreviousPage}} nodes{{__typename \
         ...on AssignedEvent{{createdAt {actors}}} \
         ...on UnassignedEvent{{createdAt {actors}}}}}}}"
    );
    if triage {
        return issue_fragment(
            "url state isDraft reviewDecision",
            "links:",
            &assignments,
            true,
        );
    }
    let assignees = assignees_fragment(true);
    let comments = comments_fragment(true);
    format!("fragment S on Issue{{{assignments} {assignees} {comments}}}")
}

pub(super) enum Projection<'a> {
    Activity,
    Triage(&'a mut BTreeMap<u64, triage::Observation>),
    Timeline(&'a mut TimelineProjection),
}

impl Projection<'_> {
    fn observe(
        &mut self,
        number: u64,
        history: &History,
        observation: triage::Observation,
        stale: bool,
    ) {
        match self {
            Self::Activity => {}
            Self::Triage(rows) => {
                rows.insert(number, observation);
            }
            Self::Timeline(rows) => rows.observe(number, history, observation.observed_at, stale),
        }
    }
}

impl GitHubClient {
    /// Inspect one repository's verified Wave issue numbers in [start, end).
    /// Only uncached issues require authentication, and offline runs never
    /// attempt credential discovery.
    pub fn activity(
        &self,
        store: &Store,
        repo: &str,
        numbers: &[u64],
        window: Range<DateTime<Utc>>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<ActivityBatch> {
        self.collect_activity(
            store,
            (repo, numbers),
            window,
            freshness,
            now,
            Projection::Activity,
        )
    }

    pub(super) fn collect_activity(
        &self,
        store: &Store,
        (repo, numbers): (&str, &[u64]),
        window: Range<DateTime<Utc>>,
        freshness: Freshness,
        now: DateTime<Utc>,
        mut projection: Projection<'_>,
    ) -> Result<ActivityBatch> {
        ensure!(window.start < window.end, "invalid wave activity window");
        ensure!(window.start <= now, "wave activity window has not started");
        let repo = valid_repo(repo)?;
        let before = self.gateway.metrics().requests;
        let mut batch = ActivityBatch::default();
        let mut samples = Vec::new();
        let mut pending = Vec::new();
        let mut stale = 0;
        let triage = matches!(projection, Projection::Triage(_));
        let timeline = matches!(projection, Projection::Timeline(_));
        let numbers: BTreeSet<_> = numbers.iter().copied().collect();
        batch.summary.verified_issues = numbers.len();
        for number in numbers {
            let key = activity_key(&repo, number)?;
            let page = read_cache(store, &key)?;
            // Look for the snapshot before the page is ruled out for this
            // window: a refresh rewrites the page for every wave.
            let saved = page.as_ref().and_then(saved_snapshot);
            let page =
                page.filter(|page| page.fetched_at >= window.start && page.fetched_at <= now);
            // A plain refresh may have kept an older snapshot. Triage reads
            // the whole page as of that snapshot so its evidence agrees.
            let snapshot_at = saved
                .as_ref()
                .map(|(_, at)| *at)
                .filter(|at| triage && *at >= window.start);
            // A sample taken just before the wave ended can still be within
            // the TTL. It cannot establish what happened in the final gap.
            let as_of = page
                .as_ref()
                .map(|page| snapshot_at.unwrap_or(page.fetched_at))
                .filter(|at| now < window.end || *at >= window.end);
            let missing_snapshot = triage && snapshot_at.is_none();
            let missing_timeline = timeline
                && page
                    .as_ref()
                    .is_some_and(|page| page.body["timeline_evidence"].is_null());
            if freshness.allows_fetch(as_of, self.ttl, now)
                || ((missing_snapshot || missing_timeline) && freshness != Freshness::Offline)
            {
                pending.push(Pending {
                    number,
                    key,
                    saved,
                    learned: None,
                    tried: false,
                });
            } else if let Some(page) = page {
                let mut history: History = serde_json::from_value(page.body)
                    .context("invalid cached assignment history")?;
                if snapshot_at.is_none() {
                    history.snapshot = None;
                }
                let at = snapshot_at.unwrap_or(page.fetched_at);
                let (sample, row) = history.observe(&window, at, &mut batch.summary);
                samples.extend(sample);
                let old = Freshness::Default.allows_fetch(as_of, self.ttl, now);
                projection.observe(number, &history, row, old);
                batch.summary.cached_issues += 1;
                stale += usize::from(old);
            }
        }

        // Triage reads pull requests and reviews too, which GitHub cannot
        // always finish for a full batch. Every failure halves the batches of
        // the issues in it, and that is saved like the answers: a rerun goes
        // on from there even if this run has no budget left to do so.
        let sizes_key = format!("triage-failed:v1:{repo}");
        let mut sizes = if triage && !pending.is_empty() {
            BatchSizes::load(store, &sizes_key, self.ttl, now)?
        } else {
            BatchSizes::default()
        };
        for issue in &mut pending {
            issue.learned = sizes.issues.get(&issue.number).copied();
        }
        let mut pace = Pace::new(sizes.size.map_or(BATCH_SIZE, |size| size.limit.max(1)));
        let mut alone = 0;
        let mut reason = String::new();
        while !pending.is_empty() {
            if pace.outage() {
                batch.warnings.push(format!(
                    "GitHub is failing every triage query, down to single issues ({reason}); the check stopped with {} issue(s) left, rerun later or check them on GitHub",
                    pending.len() + alone
                ));
                alone = 0;
                break;
            }
            if pace.hopeless()
                && pending
                    .iter()
                    .all(|issue| issue.tried || issue.limit() == 0)
            {
                let left = pending.len();
                let next = if pending.iter().all(|issue| issue.limit() == 0) {
                    "that failed alone before; check them on GitHub or rerun later"
                } else {
                    "left; rerun to continue in smaller batches"
                };
                batch.warnings.push(format!(
                    "GitHub kept failing the triage query ({reason}); the check stopped with {left} issue(s) {next}"
                ));
                break;
            }
            // Largest batches first: they hold the issues least likely to
            // fail. Issues that failed alone take turns at the end.
            pending.sort_by_key(|issue| {
                (
                    std::cmp::Reverse(issue.limit()),
                    issue.learned.map(|learned| learned.at),
                )
            });
            let limit = pending[0].limit();
            // At a reduced size every issue that allows it can join. At full
            // size keep the ones that have not failed apart from the others.
            let count = pending
                .iter()
                .take(pace.size.min(limit.max(1)))
                .take_while(|issue| issue.limit() == limit || issue.limit() >= pace.size)
                .count();
            if let Some(reason) = self.halted.get() {
                batch.warnings.push(reason.clone());
                break;
            }
            let Some(token) = self.token.get_or_init(github_token) else {
                batch.warnings.push("GitHub assignment activity needs a token; set GITHUB_TOKEN or GH_TOKEN, or run 'gh auth login'".into());
                break;
            };
            let mut chunk: Vec<_> = pending.drain(..count).collect();
            let issues: Vec<_> = chunk
                .iter()
                .map(|issue| (repo.as_str(), issue.number))
                .collect();
            let (body, aliases) = query_with_fields(&issues, &fields(triage));
            let request = GraphQlRequest {
                bearer_token: token.clone(),
                body: serde_json::to_vec(&body)?,
            };
            let response = self.gateway.github_graphql::<Value>(&request);
            if let Some(cause) = overloaded(&response).filter(|_| triage) {
                reason = cause;
                pace.fail(chunk.iter().map(|issue| issue.number).collect());
                let half = match chunk.len() {
                    1 => 0,
                    count => count.div_ceil(2),
                };
                let suspected = std::mem::take(&mut sizes.suspected);
                for issue in chunk.iter_mut().chain(&mut pending) {
                    if let Some(learned) = suspected.get(&issue.number) {
                        issue.learned = Some(*learned);
                    }
                }
                sizes.issues.extend(suspected);
                for issue in &mut chunk {
                    issue.tried = true;
                    // Keep a smaller size, and its turn among the others.
                    if half > 0 && issue.limit() <= half {
                        continue;
                    }
                    let learned = Learned {
                        limit: half,
                        at: now,
                    };
                    issue.learned = Some(learned);
                    sizes.issues.insert(issue.number, learned);
                }
                sizes.save(store, &sizes_key, now)?;
                if half == 0 {
                    alone += 1;
                } else {
                    pending.append(&mut chunk);
                }
                continue;
            }
            let body = match response {
                Ok(response) => response.body.unwrap_or(Value::Null),
                Err(error) if error.is::<BudgetExhausted>() => {
                    batch.warnings.push(BUDGET_WARNING.into());
                    break;
                }
                Err(error) => {
                    batch
                        .warnings
                        .push(self.halted.get_or_init(|| halt_reason(&error)).clone());
                    break;
                }
            };
            let errors = body["errors"].as_array().map_or(&[][..], Vec::as_slice);
            if errors.iter().any(rate_limited) {
                batch.warnings.push(
                    self.halted
                        .get_or_init(|| {
                            "GitHub's rate limit is used up; the activity check stopped".into()
                        })
                        .clone(),
                );
                break;
            }
            if let Some(error) = errors.iter().find(|error| query_failed(error)) {
                batch.warnings.push(format!(
                    "GitHub activity query failed: {}",
                    error_message(error)
                ));
                break;
            }
            let repository = &body["data"]["r0"];
            if !repository["nameWithOwner"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(&repo))
            {
                batch.warnings.push(format!(
                    "GitHub could not verify repository {repo} for activity"
                ));
                break;
            }
            let known = sizes.issues.len() + sizes.suspected.len();
            sizes.suspected.clear();
            for (issue, (_, alias)) in chunk.iter().zip(aliases) {
                if errors.iter().any(|error| error["path"][1] == alias) {
                    continue;
                }
                let Some(mut history) = History::parse(&repo, issue.number, &repository[&alias])
                else {
                    continue;
                };
                // A plain refresh neither reads nor redates triage evidence.
                if let Some((snapshot, at)) = issue.saved.clone().filter(|_| !triage) {
                    history.snapshot = Some(snapshot);
                    history.snapshot_at = Some(at);
                }
                write_history(store, &issue.key, &history, now)?;
                sizes.issues.remove(&issue.number);
                let (sample, row) = history.observe(&window, now, &mut batch.summary);
                samples.extend(sample);
                projection.observe(issue.number, &history, row, false);
            }
            let size = pace.answer(chunk.len());
            if sizes.issues.len() < known || size != sizes.size.map(|size| size.limit) {
                sizes.size = size.map(|limit| Learned { limit, at: now });
                sizes.save(store, &sizes_key, now)?;
            }
        }
        if pace.outage() {
            sizes.suspected = std::mem::take(&mut sizes.issues);
            sizes.save(store, &sizes_key, now)?;
        }
        if alone > 0 {
            batch.warnings.push(format!(
                "GitHub could not answer the triage query for {alone} issue(s) even one at a time ({reason}); check them on GitHub or rerun later"
            ));
        }
        let summary = &mut batch.summary;
        summary.requests = self.gateway.metrics().requests.saturating_sub(before);
        summary.timing_samples = samples.len();
        if !samples.is_empty() {
            samples.sort_unstable();
            let middle = samples.len() / 2;
            summary.median_seconds =
                Some((samples[(samples.len() - 1) / 2] + samples[middle]) as f64 / 2.0);
        }
        let unknown = summary.verified_issues - summary.observed_issues;
        if unknown > 0 {
            batch.warnings.push(if freshness == Freshness::Offline {
                format!("no cached activity in the wave for {unknown} issues in offline mode")
            } else {
                format!("GitHub assignment activity is unknown for {unknown} issues")
            });
        }
        if stale > 0 {
            batch.warnings.push(format!(
                "using stale GitHub activity for {stale} issues; see observation times"
            ));
        }
        if summary.complete_issues < summary.observed_issues {
            let impact = if timeline {
                "visible applicant counts may be lower bounds"
            } else {
                "counts may be lower bounds and timing excludes incomplete histories"
            };
            batch.warnings.push(format!(
                "incomplete GitHub activity or comments; {impact} (latest {TIMELINE_EVENTS} assignment events and {COMMENTS} comments per issue)"
            ));
        }
        batch.partial = stale > 0 || summary.complete_issues < summary.verified_issues;
        Ok(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{HostPolicy, HttpResponse, HttpTransport, TransportError};
    use crate::github::tests::{graphql, refused, scripted};
    use chrono::TimeDelta;
    use std::sync::Mutex;

    fn at(seconds: i64) -> DateTime<Utc> {
        "2026-05-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::seconds(seconds)
    }

    fn node(events: &[(i64, &str, &str)], applications: &[i64]) -> Value {
        let events: Vec<_> = events
            .iter()
            .map(|&(s, kind, login)| {
                json!({
                    "__typename": kind, "createdAt": at(s), "assignee": {"login": login}
                })
            })
            .collect();
        let comments: Vec<_> = applications
            .iter()
            .map(|&s| {
                json!({
                    "author": {"__typename":"User", "login":"applicant"},
                    "body": "Applicant has applied to work on this issue.", "createdAt": at(s)
                })
            })
            .collect();
        json!({
            "timelineItems": {"pageInfo":{"hasPreviousPage":false}, "nodes":events},
            "comments": {"pageInfo":{"hasPreviousPage":false}, "nodes":comments}
        })
    }

    fn answer(numbers: impl IntoIterator<Item = u64>) -> Value {
        let mut repo = json!({"nameWithOwner":"O/R"});
        for number in numbers {
            repo[format!("i{number}")] = node(&[(10, "AssignedEvent", "sam")], &[5]);
        }
        json!({"data":{"r0":repo}})
    }

    /// An open, unassigned issue as the triage query selects it.
    fn triage_node(applications: &[i64], prs: Value) -> Value {
        let mut issue = node(&[], applications);
        issue["links"] = json!({"nodes":[],"pageInfo":{"hasPreviousPage":false}});
        issue["state"] = json!("OPEN");
        issue["assignees"] = json!({"nodes":[]});
        issue["closedByPullRequestsReferences"] =
            json!({"nodes":prs,"pageInfo":{"hasNextPage":false}});
        issue
    }

    fn triage_answer(numbers: impl IntoIterator<Item = u64>) -> Value {
        let mut repo = json!({"nameWithOwner":"O/R"});
        for number in numbers {
            repo[format!("i{number}")] = triage_node(&[], json!([]));
        }
        json!({"data":{"r0":repo}})
    }

    fn open_issues(count: u64) -> BTreeMap<u64, Value> {
        (1..=count).map(|n| (n, json!({"state":"open"}))).collect()
    }

    fn overload() -> Value {
        json!({"errors":[{"message":"Something went wrong while executing your query."}]})
    }

    fn reviewed_pr() -> Value {
        json!([{"url":"https://github.com/O/R/pull/9","state":"OPEN","isDraft":false,
            "reviewDecision":"APPROVED"}])
    }

    #[test]
    fn a_plain_refresh_in_a_later_window_keeps_the_triage_snapshot() -> Result<()> {
        let store = Store::memory()?;
        let issues = open_issues(1);
        cache_activity(&store, "o/r", 1, &triage_node(&[5], reviewed_pr()), at(100))?;
        let mut later = triage_answer([1]);
        later["data"]["r0"]["i1"]["state"] = json!("CLOSED");
        let script = scripted(2, Some("fixture"), [graphql(answer([1])), graphql(later)])?;
        let next = at(200)..at(400);
        let plain = script.client.activity(
            &store,
            "o/r",
            &[1],
            next.clone(),
            Freshness::Default,
            at(250),
        )?;
        assert_eq!(plain.summary.observed_at, Some(at(250)));
        assert!(!script.posted(0).0.contains("reviewDecision"));
        let read = |window, mode| {
            script
                .client
                .triage(&store, "o/r", &issues, window, mode, at(300))
        };
        let earlier = read(at(0)..at(200), Freshness::Offline)?;
        let row = &earlier.data["issues"][0];
        assert_eq!(row["group"], "open_pr", "{row}");
        assert_eq!(row["prs"][0]["review"], "approved");
        // Neither redated by the refresh nor mixed with its newer events.
        assert_eq!(row["observed_at"], json!(at(100)));
        assert!(earlier.activity.partial, "read before the window ended");
        // In the later window that snapshot is too old to describe the issue.
        let unread = read(next.clone(), Freshness::Offline)?;
        assert_eq!(unread.data["issues"][0]["group"], "unknown");
        assert_eq!(unread.data["issues"][0]["observed_at"], json!(at(250)));
        assert_eq!(script.requests(), 1);
        let current = read(next, Freshness::Default)?;
        assert_eq!(current.data["issues"][0]["group"], "closed_unconfirmed");
        assert_eq!(script.requests(), 2);
        assert!(script.posted(1).0.contains("reviewDecision"));
        Ok(())
    }

    #[test]
    fn a_plain_refresh_never_sends_the_triage_query_and_keeps_its_evidence() -> Result<()> {
        let store = Store::memory()?;
        let window = at(0)..at(90_000);
        cache_activity(&store, "o/r", 1, &triage_node(&[5], reviewed_pr()), at(100))?;
        let script = scripted(
            2,
            Some("fixture"),
            [graphql(answer([1, 2])), graphql(answer([1, 2]))],
        )?;
        // Twice: a kept snapshot must survive the next refresh too.
        for (i, now) in [at(150), at(200)].into_iter().enumerate() {
            script.client.activity(
                &store,
                "o/r",
                &[1, 2],
                window.clone(),
                Freshness::Fresh,
                now,
            )?;
            let query = script.posted(i).0;
            for field in ["reviewDecision", "closedByPullRequestsReferences", "links:"] {
                assert!(!query.contains(field), "{query}");
            }
        }
        let triage = script.client.triage(
            &store,
            "o/r",
            &open_issues(2),
            window,
            Freshness::Offline,
            at(200),
        )?;
        let rows = &triage.data["issues"];
        assert_eq!(rows[0]["group"], "open_pr");
        assert_eq!(rows[0]["observed_at"], json!(at(100)));
        assert_eq!(rows[1]["group"], "unknown");
        Ok(())
    }

    #[test]
    fn triage_retries_a_batch_github_cannot_finish_in_smaller_ones() -> Result<()> {
        let bad_gateway = || refused(502, None);
        // GitHub names a field of one issue although the whole query was too
        // expensive, and nulls what it did not reach.
        let mut limited = triage_answer(1..2);
        limited["data"]["r0"]["i1"] = Value::Null;
        limited["errors"] = json!([{"type":"RESOURCE_LIMITS_EXCEEDED",
            "path":["r0","i1","timelineItems"],"message":"Resource limits exceeded."}]);
        for failure in [
            vec![graphql(overload())],
            vec![graphql(limited)],
            vec![bad_gateway(), bad_gateway(), bad_gateway()],
        ] {
            let store = Store::memory()?;
            let failed = failure.len();
            let mut exchanges = failure;
            // Issues that have not failed yet come first.
            for range in [101..131, 1..51, 51..101] {
                exchanges.push(graphql(triage_answer(range)));
            }
            let script = scripted(6, Some("fixture"), exchanges)?;
            let batch = script.client.triage(
                &store,
                "o/r",
                &open_issues(130),
                at(0)..at(90_000),
                Freshness::Default,
                at(100),
            )?;
            assert!(!batch.activity.partial, "{:?}", batch.activity.warnings);
            assert_eq!(batch.data["counts"], json!({"no_applications":130}));
            let sizes: Vec<_> = (0..failed + 3)
                .map(|i| script.posted(i).0.matches(":issue(").count())
                .collect();
            assert_eq!(sizes[..failed], vec![100; failed]);
            assert_eq!(sizes[failed..], [30, 50, 50]);
        }
        Ok(())
    }

    #[test]
    fn a_budget_stop_while_splitting_is_partial_and_resumes() -> Result<()> {
        let store = Store::memory()?;
        let issues = open_issues(100);
        let read = |client: &GitHubClient| {
            client.triage(
                &store,
                "o/r",
                &issues,
                at(0)..at(90_000),
                Freshness::Default,
                at(100),
            )
        };
        let first = scripted(
            2,
            Some("fixture"),
            [graphql(overload()), graphql(triage_answer(1..51))],
        )?;
        let stopped = read(&first.client)?;
        assert!(stopped.activity.partial);
        assert!(
            stopped
                .activity
                .warnings
                .iter()
                .any(|s| s.contains("budget")),
            "{:?}",
            stopped.activity.warnings
        );
        assert_eq!(
            stopped.data["counts"],
            json!({"no_applications":50,"unknown":50})
        );
        let retry = scripted(1, Some("fixture"), [graphql(triage_answer(51..101))])?;
        let resumed = read(&retry.client)?;
        assert!(!resumed.activity.partial, "{:?}", resumed.activity.warnings);
        assert_eq!(retry.posted(0).0.matches(":issue(").count(), 50);
        Ok(())
    }

    #[test]
    fn an_issue_github_cannot_answer_does_not_hold_up_the_others() -> Result<()> {
        let read = |count, exchanges: Vec<_>| -> Result<_> {
            let script = scripted(10, Some("fixture"), exchanges)?;
            let batch = script.client.triage(
                &Store::memory()?,
                "o/r",
                &open_issues(count),
                at(0)..at(90_000),
                Freshness::Default,
                at(100),
            )?;
            assert!(batch.activity.partial);
            Ok((batch, script.requests()))
        };
        let fail = || graphql(overload());
        // #1 fails alone, after the others were answered.
        let (batch, requests) = read(
            4,
            vec![
                fail(),
                fail(),
                graphql(triage_answer([3, 4])),
                fail(),
                graphql(triage_answer([2])),
            ],
        )?;
        assert_eq!(requests, 5);
        assert_eq!(
            batch.data["counts"],
            json!({"no_applications":3,"unknown":1})
        );
        let warnings = batch.activity.warnings.join("; ");
        assert!(
            warnings.contains("triage query for 1 issue(s)")
                && warnings.contains("Something went wrong"),
            "{warnings}"
        );
        // GitHub does not answer at all: every issue is tried alone once.
        let (batch, requests) = read(5, (0..8).map(|_| fail()).collect())?;
        assert_eq!(requests, 8);
        let warnings = batch.activity.warnings.join("; ");
        assert!(
            warnings.contains("triage query for 5 issue(s)"),
            "{warnings}"
        );
        assert_eq!(batch.data["counts"], json!({"unknown":5}));
        // A smaller query cannot find a missing repository.
        let missing = json!({"errors":[{"type":"NOT_FOUND","path":["r0"],"message":"gone"}]});
        assert_eq!(read(10, vec![graphql(missing)])?.1, 1);
        Ok(())
    }

    /// Whether GitHub fails a query, from its place in the run and its issues.
    type Fails = dyn Fn(usize, &[u64]) -> bool + Send + Sync;

    /// GitHub answering some queries and failing the others.
    struct Flaky {
        fails: Box<Fails>,
        status: u16,
        posted: Arc<Mutex<Vec<Vec<u64>>>>,
    }

    impl HttpTransport for Flaky {
        fn get(
            &self,
            _: &GetRequest,
            _: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            unreachable!("triage reads GraphQL only")
        }

        fn post_graphql(
            &self,
            request: &GraphQlRequest,
            _: &Url,
            _: Duration,
        ) -> std::result::Result<HttpResponse, TransportError> {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let numbers: Vec<u64> = body["query"]
                .as_str()
                .unwrap()
                .split(":issue(number:")
                .skip(1)
                .map(|rest| rest.split(')').next().unwrap().parse().unwrap())
                .collect();
            let mut posted = self.posted.lock().unwrap();
            let failed = (self.fails)(posted.len(), &numbers);
            posted.push(numbers.clone());
            let (status, body) = if failed {
                (self.status, overload())
            } else {
                (200, triage_answer(numbers))
            };
            Ok(HttpResponse {
                status,
                headers: header::HeaderMap::new(),
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
    }

    /// One CLI run: a new client and budget over the same cache.
    fn flaky_run(
        store: &Store,
        count: u64,
        budget: u32,
        status: u16,
        fails: impl Fn(usize, &[u64]) -> bool + Send + Sync + 'static,
    ) -> Result<(triage::TriageBatch, Vec<Vec<u64>>)> {
        let posted = Arc::new(Mutex::new(Vec::new()));
        // Same attempts per query as in production, without the waits.
        let unpaced = HostPolicy {
            rate_per_second: 1000.0,
            burst: 1000,
            retry_base: Duration::ZERO,
            ..HostPolicy::default()
        };
        let gateway = Gateway::with_policies(
            budget,
            unpaced,
            unpaced,
            Flaky {
                fails: Box::new(fails),
                status,
                posted: Arc::clone(&posted),
            },
        )?;
        let client = GitHubClient::with_token(
            Arc::new(gateway),
            Duration::from_secs(1800),
            Some("fixture".into()),
        );
        let batch = client.triage(
            store,
            "o/r",
            &open_issues(count),
            at(0)..at(90_000),
            Freshness::Default,
            at(100),
        )?;
        let posted = std::mem::take(&mut *posted.lock().unwrap());
        Ok((batch, posted))
    }

    /// Every query that holds one of these issues fails.
    fn holding(bad: &[u64]) -> impl Fn(usize, &[u64]) -> bool + Send + Sync {
        let bad = bad.to_vec();
        move |_, numbers| numbers.iter().any(|number| bad.contains(number))
    }

    /// Every query for more than `most` issues fails.
    fn over(most: usize) -> impl Fn(usize, &[u64]) -> bool + Send + Sync {
        move |_, numbers| numbers.len() > most
    }

    #[test]
    fn a_query_too_large_for_every_batch_settles_in_one_run() -> Result<()> {
        // Halving one batch after another takes 19, 30 and 42 requests.
        for (count, most, requests) in [(100, 10, 21), (100, 5, 32), (500, 20, 44)] {
            let store = Store::memory()?;
            let (batch, posted) = flaky_run(&store, count, 45, 200, over(most))?;
            assert_eq!(
                batch.data["counts"],
                json!({"no_applications":count}),
                "{count} issues, at most {most}: {:?}",
                posted.iter().map(Vec::len).collect::<Vec<_>>()
            );
            assert_eq!(posted.len(), requests);
        }
        Ok(())
    }

    #[test]
    fn server_errors_on_large_batches_leave_room_for_small_ones() -> Result<()> {
        let store = Store::memory()?;
        let (first, _) = flaky_run(&store, 100, 20, 502, over(10))?;
        // Five failures of three attempts each, then five answers.
        assert_eq!(first.data["counts"]["no_applications"], 35);
        // The size that worked is remembered: no more failures.
        let (second, posted) = flaky_run(&store, 100, 20, 502, over(10))?;
        assert_eq!(second.data["counts"], json!({"no_applications":100}));
        assert!(posted.iter().all(|numbers| numbers.len() <= 10));
        Ok(())
    }

    #[test]
    fn a_passing_failure_does_not_shrink_the_other_batches() -> Result<()> {
        let sizes = |posted: &[Vec<u64>]| posted.iter().map(Vec::len).collect::<Vec<_>>();
        let store = Store::memory()?;
        let (batch, posted) = flaky_run(&store, 500, 45, 200, |query, _| query == 0)?;
        assert_eq!(batch.data["counts"], json!({"no_applications":500}));
        assert_eq!(sizes(&posted), [100, 100, 100, 100, 100, 50, 50]);
        // After a longer one the batches grow back to full size.
        let store = Store::memory()?;
        let (batch, posted) = flaky_run(&store, 1000, 45, 200, |query, _| query < 6)?;
        assert_eq!(batch.data["counts"], json!({"no_applications":1000}));
        assert!(sizes(&posted)[6..].contains(&100), "{:?}", sizes(&posted));
        Ok(())
    }

    /// The saved batch sizes, as another run would read them.
    fn saved_sizes(store: &Store) -> Result<Value> {
        Ok(read_cache(store, "triage-failed:v1:o/r")?.map_or(Value::Null, |page| page.body))
    }

    #[test]
    fn an_outage_stops_early_and_costs_the_next_run_nothing() -> Result<()> {
        // Nine queries, of three attempts each when GitHub answers 502.
        for (status, requests) in [(200, 9), (502, 27)] {
            for outages in 1..=3 {
                let store = Store::memory()?;
                for _ in 0..outages {
                    let (batch, posted) = flaky_run(&store, 500, 50, status, |_, _| true)?;
                    assert!(posted.len() <= requests, "{} requests", posted.len());
                    assert_eq!(posted.last().unwrap().len(), 1);
                    assert_eq!(saved_sizes(&store)?["issues"], json!({}));
                    assert!(batch.activity.partial);
                    let warnings = batch.activity.warnings.join("; ");
                    assert!(
                        warnings.contains("GitHub is failing every triage query")
                            && warnings.contains("500 issue(s) left"),
                        "{warnings}"
                    );
                }
                let (batch, posted) = flaky_run(&store, 500, 50, status, |_, _| false)?;
                assert_eq!(batch.data["counts"], json!({"no_applications":500}));
                assert_eq!(posted.len(), 5, "after {outages} outage(s)");
            }
        }
        Ok(())
    }

    #[test]
    fn only_failing_issues_left_cost_every_rerun_the_same() -> Result<()> {
        let store = Store::memory()?;
        let mut saved = Vec::new();
        for _ in 0..6 {
            let (batch, posted) = flaky_run(&store, 12, 50, 200, |_, _| true)?;
            assert_eq!(posted.len(), 8);
            assert!(batch.activity.partial);
            let warnings = batch.activity.warnings.join("; ");
            assert!(
                warnings.contains("GitHub is failing every triage query"),
                "{warnings}"
            );
            saved.push(saved_sizes(&store)?);
        }
        // Nothing but the same twelve issues is remembered.
        for sizes in &saved {
            assert_eq!(sizes["issues"], json!({}));
            assert_eq!(sizes["suspected"].as_object().unwrap().len(), 12);
        }
        // Too few to look like an outage: each is known to fail alone.
        let store = Store::memory()?;
        for expected in [5, 3, 3] {
            let (batch, posted) = flaky_run(&store, 3, 50, 200, |_, _| true)?;
            assert_eq!(posted.len(), expected);
            let warnings = batch.activity.warnings.join("; ");
            assert!(
                warnings.contains("triage query for 3 issue(s) even one at a time"),
                "{warnings}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_bad_issue_during_a_size_trial_does_not_save_the_trial_size() -> Result<()> {
        let store = Store::memory()?;
        for _ in 0..3 {
            flaky_run(&store, 300, 40, 200, |_, numbers| {
                numbers.len() > 10 || numbers.contains(&7)
            })?;
            assert_eq!(saved_sizes(&store)?["size"]["limit"], 7);
        }
        Ok(())
    }

    #[test]
    fn a_small_answer_does_not_end_a_size_trial() -> Result<()> {
        let store = Store::memory()?;
        let (batch, posted) = flaky_run(&store, 500, 45, 200, over(60))?;
        assert_eq!(batch.data["counts"], json!({"no_applications":500}));
        assert_eq!(
            posted.iter().map(Vec::len).collect::<Vec<_>>(),
            [100, 100, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50]
        );
        assert_eq!(saved_sizes(&store)?["size"]["limit"], 50);
        Ok(())
    }

    #[test]
    fn triage_stops_only_after_small_batches_failed_too() -> Result<()> {
        let store = Store::memory()?;
        let (batch, posted) = flaky_run(&store, 100, 45, 200, |_, _| true)?;
        assert_eq!(posted.last().unwrap().len(), 1);
        assert!(posted.len() < 15, "{}", posted.len());
        let warnings = batch.activity.warnings.join("; ");
        assert!(
            warnings.contains("GitHub is failing every triage query"),
            "{warnings}"
        );
        // Once every issue failed alone no smaller batch is left to promise.
        let store = Store::memory()?;
        let alone = Learned {
            limit: 0,
            at: at(100),
        };
        let sizes = BatchSizes {
            issues: (1..=9).map(|number| (number, alone)).collect(),
            ..BatchSizes::default()
        };
        sizes.save(&store, "triage-failed:v1:o/r", at(100))?;
        let (batch, posted) = flaky_run(&store, 9, 45, 200, |_, _| true)?;
        assert_eq!(posted.len(), 8);
        let warnings = batch.activity.warnings.join("; ");
        assert!(
            warnings.contains("1 issue(s) that failed alone before")
                && !warnings.contains("smaller batches"),
            "{warnings}"
        );
        Ok(())
    }

    #[test]
    fn damaged_batch_sizes_neither_fail_triage_nor_oversize_it() -> Result<()> {
        let damage = |store: &Store, set: &str| {
            store.conn.execute(
                &format!("UPDATE github_cache SET {set} WHERE url LIKE 'triage-failed:%'"),
                [],
            )
        };
        let store = Store::memory()?;
        flaky_run(&store, 150, 2, 200, |_, _| true)?;
        for limit in [50, 25] {
            let set = format!("body=replace(body,'\"limit\":{limit}','\"limit\":5000')");
            assert_eq!(damage(&store, &set)?, 1);
        }
        let (batch, posted) = flaky_run(&store, 150, 45, 200, |_, _| false)?;
        assert!(posted.iter().all(|numbers| numbers.len() <= BATCH_SIZE));
        assert_eq!(batch.data["counts"], json!({"no_applications":150}));
        for set in ["body='{'", "fetched_at='yesterday'"] {
            let store = Store::memory()?;
            flaky_run(&store, 100, 1, 200, |_, _| true)?;
            assert_eq!(damage(&store, set)?, 1);
            let (_, posted) = flaky_run(&store, 100, 1, 200, |_, _| true)?;
            assert_eq!(posted[0].len(), 100, "{set}");
            // The unreadable row was replaced, so progress is saved again.
            let (_, posted) = flaky_run(&store, 100, 1, 200, |_, _| true)?;
            assert_eq!(posted[0].len(), 50, "{set}");
        }
        Ok(())
    }

    #[test]
    fn a_failing_first_issue_cannot_stall_reruns_on_a_small_budget() -> Result<()> {
        let store = Store::memory()?;
        // The gateway sends each failing query three times. Five of them (100,
        // 50, 25, 13 and 7 issues), four answers and one cut-off attempt.
        let (first, posted) = flaky_run(&store, 100, 20, 502, holding(&[1]))?;
        assert_eq!(posted.len(), 20);
        assert_eq!(
            first.data["counts"],
            json!({"no_applications":93,"unknown":7})
        );
        assert!(first.activity.partial);
        // The rerun starts from the size that failed, not from scratch.
        let (second, posted) = flaky_run(&store, 100, 20, 502, holding(&[1]))?;
        assert_eq!(posted[0], [1, 2, 3, 4]);
        // #1 fails with 4, 2 and 1 issues; #5-7, #3-4 and #2 are answered.
        assert_eq!(posted.len(), 12);
        assert_eq!(
            second.data["counts"],
            json!({"no_applications":99,"unknown":1})
        );
        let warnings = second.activity.warnings.join("; ");
        assert!(
            warnings.contains("triage query for 1 issue(s)") && warnings.contains("HTTP 502"),
            "{warnings}"
        );
        Ok(())
    }

    #[test]
    fn reruns_converge_with_room_for_a_single_failing_query() -> Result<()> {
        let store = Store::memory()?;
        let mut unknown = vec![8];
        while unknown.len() < 9 && *unknown.last().unwrap() > 1 {
            let (batch, _) = flaky_run(&store, 8, 3, 502, holding(&[1]))?;
            unknown.push(batch.data["counts"]["unknown"].as_u64().unwrap());
        }
        assert_eq!(unknown.last(), Some(&1), "{unknown:?}");
        Ok(())
    }

    #[test]
    fn failing_issues_left_from_another_run_do_not_hide_the_rest() -> Result<()> {
        let store = Store::memory()?;
        let bad = [3, 40, 80];
        for number in (1..=100).filter(|number| !bad.contains(number)) {
            cache_activity(&store, "o/r", number, &triage_node(&[], json!([])), at(100))?;
        }
        // An execution error comes with HTTP 200 and is not sent again.
        let (first, posted) = flaky_run(&store, 300, 10, 200, holding(&bad))?;
        assert_eq!(posted.len(), 10);
        assert_eq!(
            first.data["counts"],
            json!({"no_applications":287,"unknown":13})
        );
        let (second, _) = flaky_run(&store, 300, 10, 200, holding(&bad))?;
        assert_eq!(
            second.data["counts"],
            json!({"no_applications":297,"unknown":3})
        );
        Ok(())
    }

    #[test]
    fn refusals_and_plain_activity_are_never_split() -> Result<()> {
        let limited = || graphql(json!({"errors":[{"type":"RATE_LIMITED","message":"slow"}]}));
        let repeat = |status, delay| (0..3).map(|_| refused(status, delay)).collect::<Vec<_>>();
        for (triage, exchanges, warning) in [
            (true, vec![refused(503, Some(60))], "HTTP 503"),
            (true, repeat(502, Some(60)), "HTTP 502; the check stopped"),
            (true, vec![refused(403, None)], "HTTP 403"),
            (true, vec![refused(404, None)], "HTTP 404"),
            (true, vec![limited()], "rate limit"),
            (false, repeat(502, None), "HTTP 502; the check stopped"),
            (
                false,
                vec![graphql(overload())],
                "query failed: Something went wrong",
            ),
        ] {
            let store = Store::memory()?;
            let sent = exchanges.len();
            // Another query would end on the budget instead.
            let script = scripted(sent as u32, Some("fixture"), exchanges)?;
            let window = at(0)..at(90_000);
            let batch = if triage {
                let issues = open_issues(100);
                let mode = Freshness::Default;
                script
                    .client
                    .triage(&store, "o/r", &issues, window, mode, at(100))?
                    .activity
            } else {
                let numbers: Vec<_> = (1..=100).collect();
                script.client.activity(
                    &store,
                    "o/r",
                    &numbers,
                    window,
                    Freshness::Default,
                    at(100),
                )?
            };
            assert!(batch.partial);
            assert_eq!(script.requests(), sent as u32);
            for i in 0..sent {
                assert_eq!(script.posted(i).0.matches(":issue(").count(), 100);
            }
            assert!(batch.warnings[0].contains(warning), "{:?}", batch.warnings);
        }
        Ok(())
    }

    #[test]
    fn no_review_decision_is_an_answer_but_a_missing_one_is_a_gap() -> Result<()> {
        for (decision, review, partial) in [
            (Some(Value::Null), "no_decision", false),
            (None, "unknown", true),
        ] {
            let mut prs = reviewed_pr();
            match decision {
                Some(value) => prs[0]["reviewDecision"] = value,
                None => {
                    prs[0].as_object_mut().unwrap().remove("reviewDecision");
                }
            }
            let store = Store::memory()?;
            cache_activity(&store, "o/r", 1, &triage_node(&[5], prs), at(100))?;
            let script = scripted(1, None, [])?;
            let batch = script.client.triage(
                &store,
                "o/r",
                &open_issues(1),
                at(0)..at(90_000),
                Freshness::Offline,
                at(100),
            )?;
            let row = &batch.data["issues"][0];
            assert_eq!(row["group"], "open_pr");
            assert_eq!(row["prs"][0]["review"], review);
            assert_eq!(batch.activity.partial, partial);
            assert_eq!(batch.activity.warnings.is_empty(), !partial);
        }
        Ok(())
    }

    #[test]
    fn triage_upgrades_legacy_history_and_recovers_after_budget_stop() -> Result<()> {
        let store = Store::memory()?;
        let issues: BTreeMap<_, _> = (1..=101).map(|n| (n, json!({"state":"open"}))).collect();
        let wave = at(0)..at(90_000);
        cache_activity(&store, "o/r", 1, &node(&[], &[0]), at(100))?;
        let response = |numbers: Range<u64>| {
            let mut repo = json!({"nameWithOwner":"O/R"});
            for n in numbers {
                let mut issue = node(&[], if n == 1 { &[0] } else { &[] });
                issue["links"] = json!({"nodes":[],"pageInfo":{"hasPreviousPage":false}});
                issue["state"] = json!("OPEN");
                issue["assignees"] = json!({"nodes":[]});
                issue["closedByPullRequestsReferences"] =
                    json!({"nodes":[],"pageInfo":{"hasNextPage":false}});
                repo[format!("i{n}")] = issue;
            }
            graphql(json!({"data":{"r0":repo}}))
        };
        let first = scripted(1, Some("fixture"), [response(1..101)])?;
        let read = |client: &GitHubClient, mode| {
            client.triage(&store, "o/r", &issues, wave.clone(), mode, at(101))
        };
        let legacy = read(&first.client, Freshness::Offline)?;
        assert_eq!(legacy.data["issues"][0]["applications"], "current");
        assert_eq!(legacy.data["counts"]["unknown"], 101);
        assert!(legacy.activity.partial);
        assert_eq!(first.requests(), 0);
        let partial = read(&first.client, Freshness::Default)?;
        assert!(
            partial.activity.partial
                && partial
                    .activity
                    .warnings
                    .iter()
                    .any(|s| s.contains("budget"))
        );
        assert_eq!(partial.data["counts"]["unknown"], 1);
        assert_eq!(first.requests(), 1);
        let retry = scripted(1, Some("fixture"), [response(101..102)])?;
        let full = read(&retry.client, Freshness::Default)?;
        assert!(!full.activity.partial, "{:?}", full.activity.warnings);
        assert_eq!(full.data["counts"]["awaiting_assignment"], 1);
        assert_eq!(full.data["counts"]["no_applications"], 100);
        assert_eq!(full.data["due_soon"], 0);
        assert_eq!(full.data["issues"][0]["wait_seconds"], 101);
        assert_eq!(retry.posted(0).0.matches(":issue(").count(), 1);
        for mode in [Freshness::Offline, Freshness::Default] {
            let cached = read(&retry.client, mode)?;
            assert_eq!(cached.data, full.data);
            assert_eq!(cached.activity.summary.cached_issues, 101);
            assert_eq!(cached.activity.summary.requests, 0);
        }
        let regular = retry.client.activity(
            &store,
            "o/r",
            &[1],
            wave.clone(),
            Freshness::Default,
            at(102),
        )?;
        assert!(!regular.partial);
        assert_eq!(retry.requests(), 1);
        let mut lean = json!({"nameWithOwner":"O/R"});
        lean["i1"] = node(&[], &[0]);
        let refresh = scripted(1, Some("fixture"), [graphql(json!({"data":{"r0":lean}}))])?;
        refresh
            .client
            .activity(&store, "o/r", &[1], wave.clone(), Freshness::Fresh, at(101))?;
        assert!(!refresh.posted(0).0.contains("reviewDecision"));
        assert_eq!(read(&refresh.client, Freshness::Offline)?.data, full.data);
        assert_eq!(refresh.requests(), 1);
        Ok(())
    }

    #[test]
    fn triage_reuses_batches_and_never_infers_review_from_open_state() -> Result<()> {
        let store = Store::memory()?;
        let mut body = answer(1..=10);
        let mut issues = BTreeMap::new();
        for number in 1..=10 {
            let issue = &mut body["data"]["r0"][format!("i{number}")];
            issue["links"] = json!({"nodes":[],"pageInfo":{"hasPreviousPage":false}});
            issue["state"] = json!("OPEN");
            issue["assignees"] = json!({"nodes":[{"login":"sam"}]});
            let mut prs = vec![];
            if number <= 6 {
                prs.push(json!({
                    "url":format!("https://github.com/O/R/pull/{number}"),
                    "state": if number == 6 {"MERGED"} else {"OPEN"},
                    "isDraft": number == 1,
                    "reviewDecision": match number {
                        2 => Some("CHANGES_REQUESTED"), 3 => Some("REVIEW_REQUIRED"),
                        4 => Some("APPROVED"), _ => None
                    },
                }));
            }
            issue["closedByPullRequestsReferences"] =
                json!({"nodes":prs,"pageInfo":{"hasNextPage":false}});
            issues.insert(number, json!({"state":"open"}));
        }
        let repo = &mut body["data"]["r0"];
        repo["i8"]["closedByPullRequestsReferences"]["nodes"] = json!([{
            "url":"https://github.com/O/R/pull/17","state":"CLOSED","isDraft":false
        }]);
        issues.get_mut(&8).unwrap()["prLink"] = json!("https://github.com/O/R/pull/42");
        repo["i7"]["timelineItems"] = node(
            &[
                (-1, "AssignedEvent", "old"),
                (0, "UnassignedEvent", "old"),
                (20, "AssignedEvent", "sam"),
                (90_000, "UnassignedEvent", "sam"),
            ],
            &[],
        )["timelineItems"]
            .take();
        repo["i8"]["comments"]["pageInfo"]["hasPreviousPage"] = json!(true);
        repo["i9"]["assignees"]["nodes"] = json!([]);
        repo["i9"]["comments"]["pageInfo"]["hasPreviousPage"] = json!(true);
        repo["i9"]["timelineItems"]["nodes"] = json!([]);
        repo["i10"]["links"]["pageInfo"]["hasPreviousPage"] = json!(true);
        let script = scripted(1, Some("fixture"), [graphql(body)])?;
        let read = |mode, now| {
            script
                .client
                .triage(&store, "o/r", &issues, at(0)..at(90_000), mode, now)
        };
        let batch = read(Freshness::Default, at(3600))?;
        assert!(batch.activity.partial);
        let rows = &batch.data["issues"];
        for (i, review) in [
            "draft",
            "changes_requested",
            "review_required",
            "approved",
            "no_decision",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(rows[i]["group"], "open_pr");
            assert_eq!(rows[i]["prs"][0]["review"], *review);
        }
        assert_eq!(rows[5]["group"], "merged_unclosed");
        assert_eq!(rows[6]["group"], "assigned_no_pr");
        assert_eq!(rows[6]["carryover"], true);
        assert_eq!(rows[6]["reassigned"], true);
        assert_eq!(rows[7]["applications"], "current");
        assert_eq!(rows[7]["group"], "unknown");
        assert_eq!(rows[8]["group"], "awaiting_assignment");
        assert_eq!(rows[8]["comments_complete"], false);
        assert_eq!(rows[8]["wait_seconds"], 3595);
        assert_eq!(rows[8]["due_soon"], true);
        assert_eq!(rows[9]["group"], "unknown");
        assert_eq!(batch.data["counts"]["open_pr"], 5);
        assert_eq!(batch.activity.summary.requests, 1);
        assert_eq!(read(Freshness::Offline, at(3600))?.data, batch.data);
        assert_eq!(read(Freshness::Offline, at(90_000))?.data["due_soon"], 0);
        let query = script.posted(0).0;
        assert!(query.contains("reviewDecision") && query.contains("links:timelineItems"));
        assert_eq!(query.matches('{').count(), query.matches('}').count());
        assert_eq!(query.matches(":issue(").count(), 10);
        assert_eq!(script.requests(), 1);
        Ok(())
    }

    #[test]
    fn activity_counts_distinct_issues_across_boundaries_and_reassignments() -> Result<()> {
        let store = Store::memory()?;
        let client = scripted(1, None, [])?.client;
        let rows = [
            node(
                &[
                    (-1, "AssignedEvent", "Sam"),
                    (0, "UnassignedEvent", "sam"),
                    (4, "AssignedEvent", "Jo"),
                    (6, "UnassignedEvent", "jo"),
                    (8, "AssignedEvent", "Sam"),
                ],
                &[-1, 3, 1],
            ),
            node(
                &[
                    (-2, "AssignedEvent", "Sam"),
                    (-1, "UnassignedEvent", "sam"),
                    (0, "AssignedEvent", "Lee"),
                    (10, "AssignedEvent", "Sam"),
                ],
                &[0],
            ),
            node(
                &[(-1, "AssignedEvent", "Rae"), (10, "UnassignedEvent", "Rae")],
                &[0],
            ),
            node(
                &[
                    (1, "AssignedEvent", "Leo"),
                    (2, "UnassignedEvent", "Leo"),
                    (4, "AssignedEvent", "Ari"),
                ],
                &[3],
            ),
            node(
                &[(2, "AssignedEvent", "Ray"), (3, "UnassignedEvent", "Ray")],
                &[-1],
            ),
        ];
        for (i, issue) in rows.iter().enumerate() {
            cache_activity(&store, "o/r", i as u64 + 1, issue, at(10 + i as i64))?;
        }
        let batch = client.activity(
            &store,
            "O/R",
            &[1, 2, 3, 4, 5, 1],
            at(0)..at(10),
            Freshness::Offline,
            at(20),
        )?;
        assert!(!batch.partial, "{:?}", batch.warnings);
        let s = batch.summary;
        assert_eq!(
            (
                s.verified_issues,
                s.complete_issues,
                s.cached_issues,
                s.requests
            ),
            (5, 5, 5, 0)
        );
        assert_eq!(
            (
                s.assigned_issues,
                s.unassigned_issues,
                s.reassigned_issues,
                s.carryover_issues
            ),
            (4, 3, 2, 2)
        );
        assert_eq!(s.last_assignment_at, Some(at(8)));
        assert_eq!((s.timing_samples, s.median_seconds), (2, Some(1.5)));
        assert_eq!(
            (s.oldest_observation_at, s.observed_at),
            (Some(at(10)), Some(at(14)))
        );
        // The same cached events give a different answer in the next wave.
        let other = client.activity(
            &store,
            "o/r",
            &[2],
            at(10)..at(20),
            Freshness::Offline,
            at(20),
        )?;
        assert_eq!(other.summary.last_assignment_at, Some(at(10)));
        assert_eq!(other.summary.timing_samples, 0);
        assert!(
            other.partial,
            "the cache predates the end of the second wave"
        );
        let refreshed = scripted(1, Some("fixture"), [graphql(answer([2]))])?
            .client
            .activity(
                &store,
                "o/r",
                &[2],
                at(10)..at(20),
                Freshness::Default,
                at(20),
            )?;
        assert!(!refreshed.partial);
        assert_eq!(refreshed.summary.requests, 1);
        Ok(())
    }

    #[test]
    fn activity_separates_incomplete_evidence_and_observation_cutoffs() -> Result<()> {
        let store = Store::memory()?;
        let client = scripted(1, None, [])?.client;
        let valid = node(
            &[(2, "AssignedEvent", "a"), (4, "AssignedEvent", "b")],
            &[1],
        );
        for (n, path) in [
            (1, "/timelineItems/pageInfo/hasPreviousPage"),
            (2, "/comments/pageInfo/hasPreviousPage"),
            (3, "/comments/nodes/0/createdAt"),
            (4, "/comments/nodes/0/author"),
            (5, "/timelineItems/nodes/0/assignee"),
        ] {
            let mut issue = valid.clone();
            *issue.pointer_mut(path).unwrap() = if n <= 2 { json!(true) } else { Value::Null };
            cache_activity(&store, "o/r", n, &issue, at(3))?;
        }
        cache_activity(&store, "o/r", 6, &valid, at(-1))?;
        cache_activity(&store, "o/r", 7, &valid, at(6))?;
        let batch = client.activity(
            &store,
            "o/r",
            &[1, 2, 3, 4, 5, 6, 7, 8],
            at(0)..at(10),
            Freshness::Offline,
            at(5),
        )?;
        assert!(batch.partial);
        let s = batch.summary;
        assert_eq!(
            (s.verified_issues, s.observed_issues, s.complete_issues),
            (8, 5, 0)
        );
        assert_eq!((s.timelines_complete, s.comments_complete), (3, 2));
        assert_eq!((s.assigned_issues, s.last_assignment_at), (5, Some(at(2))));
        assert_eq!((s.timing_samples, s.median_seconds), (0, None));
        assert_eq!(s.requests, 0);
        Ok(())
    }

    #[test]
    fn activity_batches_and_reuses_cached_issues_after_budget_stop() -> Result<()> {
        let store = Store::memory()?;
        let numbers: Vec<_> = (1..=101).collect();
        let window = at(0)..at(86400);
        let first = scripted(1, Some("fixture"), [graphql(answer(1..=100))])?;
        let batch = first.client.activity(
            &store,
            "o/r",
            &numbers,
            window.clone(),
            Freshness::Default,
            at(30),
        )?;
        assert!(batch.partial);
        assert!(batch.warnings.iter().any(|w| w.contains("budget")));
        assert_eq!(
            (batch.summary.requests, batch.summary.observed_issues),
            (1, 100)
        );
        let (query, vars) = first.posted(0);
        assert_eq!(vars, json!({"o0":"o","n0":"r"}));
        assert!(query.contains("itemTypes:[ASSIGNED_EVENT,UNASSIGNED_EVENT]"));
        assert!(query.contains("actor{login} assignee{...on Actor{login}}"));
        assert!(!query.contains("closedByPullRequestsReferences"));
        assert_eq!(query.matches(":issue(").count(), 100);
        assert_eq!(query.matches('{').count(), query.matches('}').count());

        let retry = scripted(
            2,
            Some("fixture"),
            [graphql(answer([101])), graphql(answer([1]))],
        )?;
        let batch = retry.client.activity(
            &store,
            "o/r",
            &numbers,
            window.clone(),
            Freshness::Default,
            at(40),
        )?;
        assert!(!batch.partial);
        assert_eq!(
            (batch.summary.requests, batch.summary.cached_issues),
            (1, 100)
        );
        assert_eq!(
            (batch.summary.timing_samples, batch.summary.median_seconds),
            (101, Some(5.0))
        );
        assert_eq!(retry.posted(0).0.matches(":issue(").count(), 1);
        let stale = retry.client.activity(
            &store,
            "o/r",
            &[1],
            window.clone(),
            Freshness::Offline,
            at(4000),
        )?;
        assert!(stale.partial);
        assert_eq!(
            (stale.summary.cached_issues, stale.summary.requests),
            (1, 0)
        );
        let fresh = retry
            .client
            .activity(&store, "o/r", &[1], window, Freshness::Fresh, at(50))?;
        assert_eq!(
            (fresh.summary.requests, fresh.summary.cached_issues),
            (1, 0)
        );
        assert_eq!(retry.requests(), 2);
        Ok(())
    }

    #[test]
    fn activity_does_not_request_without_auth_or_cache_failed_nodes() -> Result<()> {
        let store = Store::memory()?;
        let check = |client: &GitHubClient, mode| {
            client.activity(&store, "o/r", &[1, 2], at(0)..at(100), mode, at(20))
        };
        let unauth = scripted(1, None, [])?;
        let missing = check(&unauth.client, Freshness::Default)?;
        assert!(missing.partial && missing.warnings[0].contains("token"));
        assert_eq!(missing.summary.observed_at, None);
        let mut body = answer([1, 2]);
        body["errors"] = json!([{"path":["r0","i1","timelineItems"]}]);
        let script = scripted(
            2,
            Some("fixture"),
            [
                graphql(body),
                graphql(json!({"errors":[{"type":"RATE_LIMITED"}]})),
            ],
        )?;
        let half = check(&script.client, Freshness::Default)?;
        assert!(half.partial);
        assert_eq!(
            (half.summary.observed_issues, half.summary.requests),
            (1, 1)
        );
        let limited = check(&script.client, Freshness::Default)?;
        assert!(limited.partial && limited.warnings[0].contains("rate limit"));
        let offline = check(&unauth.client, Freshness::Offline)?;
        assert_eq!(
            (offline.summary.observed_issues, offline.summary.requests),
            (1, 0)
        );
        assert_eq!(unauth.requests(), 0);
        Ok(())
    }

    fn timeline_node(number: u64) -> Value {
        let mut issue = node(
            &[
                (-5, "AssignedEvent", "Carryover"),
                (5, "AssignedEvent", "B"),
                (7, "UnassignedEvent", "B"),
                (9, "AssignedEvent", "C"),
                (10, "UnassignedEvent", "C"),
                (11, "AssignedEvent", "Later"),
            ],
            &[],
        );
        issue["timelineItems"]["nodes"][1]["actor"] = json!({"login": "Maintainer"});
        issue["assignees"] = json!({
            "pageInfo": {"hasNextPage": false},
            "nodes": [{"login": "Later"}, {"login": "Carryover"}],
        });
        let comments: Vec<_> = [
            (-1, "Before"),
            (1, "A"),
            (2, "a"),
            (3, "B"),
            (6, "C"),
            (6, "D"),
            (9, "Equal"),
            (10, "After"),
        ]
        .iter()
        .enumerate()
        .map(|(i, &(seconds, login))| {
            json!({
                "createdAt": at(seconds),
                "author": {"__typename": "User", "login": login},
                    "url": format!("https://github.com/o/r/issues/{number}#issuecomment-{}", i + 1),
                "body": "Has applied to work on this issue. Fixture application text.",
            })
        })
        .collect();
        issue["comments"]["nodes"] = json!(comments);
        issue
    }

    #[test]
    fn timeline_replays_visible_applications_revocations_and_wave_end() -> Result<()> {
        let store = Store::memory()?;
        let complete = timeline_node(1);
        let mut truncated = timeline_node(2);
        truncated["timelineItems"]["pageInfo"]["hasPreviousPage"] = json!(true);
        truncated["comments"]["pageInfo"]["hasPreviousPage"] = json!(true);
        let script = scripted(
            1,
            Some("fixture"),
            [graphql(json!({"data": {"r0": {
                "nameWithOwner": "O/R", "i1": complete, "i2": truncated, "i3": null
            }}}))],
        )?;
        let read = |client: &GitHubClient, mode| {
            client.application_timeline(
                &store,
                ("O/R", &[3, 2, 1, 1]),
                at(0)..at(10),
                "a",
                mode,
                at(20),
            )
        };
        let batch = read(&script.client, Freshness::Default)?;
        assert_eq!(script.requests(), 1);
        let query = script.posted(0).0;
        assert_eq!(query.matches(":issue(").count(), 3);
        assert!(query.contains("nodes{createdAt url body author{__typename login}}"));
        assert!(query.contains("assignees(first:20){pageInfo{hasNextPage} nodes{login}}"));
        assert!(batch.partial);
        let row = &batch.rows[0];
        assert!(!row.partial);
        assert_eq!(row.number, 1);
        assert_eq!(row.issue_url, "https://github.com/o/r/issues/1");
        assert_eq!(
            row.wave_end_assignees,
            Some(vec!["c".into(), "carryover".into()])
        );
        assert_eq!(
            row.current_assignees,
            Some(vec!["carryover".into(), "later".into()])
        );
        assert_eq!(row.applications.len(), 6);
        assert_eq!(
            row.applications[0].url.as_deref(),
            Some("https://github.com/o/r/issues/1#issuecomment-2")
        );
        assert_eq!(
            row.events.iter().map(|event| event.at).collect::<Vec<_>>(),
            [at(5), at(7), at(9)]
        );
        assert_eq!(row.events[0].actor.as_deref(), Some("maintainer"));
        assert_eq!(row.events[0].visible_applicant_count, Some(2));
        assert_eq!(row.events[0].selected_user_position, Some(1));
        assert_eq!(row.events[0].assignee_position, Some(2));
        assert_eq!(row.events[1].kind, AssignmentKind::Unassigned);
        assert_eq!(row.events[1].visible_applicant_count, None);
        assert_eq!(row.events[2].visible_applicant_count, Some(4));
        assert_eq!(row.events[2].selected_user_position, Some(1));
        assert_eq!(row.events[2].assignee_position, None);

        let truncated = &batch.rows[1];
        assert!(truncated.partial);
        assert_eq!(truncated.events[0].visible_applicant_count, Some(2));
        assert_eq!(truncated.events[0].selected_user_position, None);
        assert_eq!(truncated.wave_end_assignees, None);
        assert!(batch.rows[2].partial);
        assert_eq!(batch.rows[2].observed_at, None);

        let offline = scripted(1, None, [])?;
        let saved = read(&offline.client, Freshness::Offline)?;
        assert_eq!(offline.requests(), 0);
        assert_eq!(
            serde_json::to_value(&batch.rows)?,
            serde_json::to_value(saved.rows)?
        );
        let body = read_cache(&store, &activity_key("o/r", 1)?)?.unwrap().body;
        assert!(!body.to_string().contains("Fixture application text"));
        Ok(())
    }

    #[test]
    fn timeline_marks_legacy_cache_and_resumes_within_the_request_budget() -> Result<()> {
        let store = Store::memory()?;
        let key = activity_key("o/r", 1)?;
        let window = at(0)..at(10);
        cache_activity(&store, "o/r", 1, &timeline_node(1), at(20))?;
        let mut old = read_cache(&store, &key)?.unwrap();
        old.body
            .as_object_mut()
            .unwrap()
            .remove("timeline_evidence");
        for event in old.body["events"].as_array_mut().unwrap() {
            event.as_object_mut().unwrap().remove("actor");
        }
        write_cache(&store, &key, &old)?;
        let offline = scripted(1, None, [])?;
        let legacy = offline.client.application_timeline(
            &store,
            ("o/r", &[1]),
            window.clone(),
            "a",
            Freshness::Offline,
            at(21),
        )?;
        assert_eq!(offline.requests(), 0);
        assert!(legacy.partial);
        assert!(legacy.warnings.iter().any(|w| w.contains("legacy")));
        assert_eq!(legacy.rows[0].events.len(), 3);
        assert_eq!(legacy.rows[0].events[0].visible_applicant_count, None);
        assert!(legacy.rows[0].applications.is_empty());

        let numbers: Vec<_> = (1..=101).collect();
        let mut first = json!({"nameWithOwner": "O/R"});
        for number in 1..=100 {
            first[format!("i{number}")] = timeline_node(number);
        }
        let script = scripted(
            1,
            Some("fixture"),
            [graphql(json!({"data": {"r0": first}}))],
        )?;
        let batch = script.client.application_timeline(
            &store,
            ("o/r", &numbers),
            window.clone(),
            "a",
            Freshness::Default,
            at(21),
        )?;
        assert_eq!(script.requests(), 1);
        assert_eq!(script.posted(0).0.matches(":issue(").count(), 100);
        assert_eq!(batch.rows.iter().filter(|row| !row.partial).count(), 100);
        assert!(batch.partial && batch.warnings.iter().any(|w| w.contains("budget")));
        assert_eq!(batch.rows[0].events[0].visible_applicant_count, Some(2));
        assert!(batch.rows[100].partial);

        let retry = scripted(
            1,
            Some("fixture"),
            [graphql(json!({"data": {"r0": {
                "nameWithOwner": "O/R", "i101": timeline_node(101)
            }}}))],
        )?;
        let complete = retry.client.application_timeline(
            &store,
            ("o/r", &numbers),
            window,
            "a",
            Freshness::Default,
            at(22),
        )?;
        assert_eq!(retry.requests(), 1);
        assert_eq!(retry.posted(0).0.matches(":issue(").count(), 1);
        assert!(!complete.partial);
        Ok(())
    }

    #[test]
    fn application_evidence_links_point_to_comments_on_the_selected_issue() {
        let link = "https://github.com/O/R/issues/1#issuecomment-2";
        assert_eq!(
            timeline::comment_url("o/r", 1, &json!(link)),
            Some(link.into())
        );
        for invalid in [
            "https://example.com/o/r/issues/1#issuecomment-2",
            "https://somebody@github.com/o/r/issues/1#issuecomment-2",
            "https://github.com/o/r/issues/1?x=1#issuecomment-2",
            "https://github.com/o/r/issues/1#issuecomment-2-extra",
            "https://github.com/o/r/issues/2#issuecomment-2",
        ] {
            assert_eq!(timeline::comment_url("o/r", 1, &json!(invalid)), None);
        }
    }
}
