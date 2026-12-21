//! Assignment history for the verified issues of one repository and wave.
//! This projection is separate from issue status: a current assignee does
//! not establish a date, and ordinary status checks need no extra fields.

use std::ops::Range;

use super::*;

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

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Assigned,
    Unassigned,
}

#[derive(Deserialize, Serialize)]
struct Event {
    at: DateTime<Utc>,
    kind: Kind,
    login: Option<String>,
}

/// Keep timestamps, not comment text. Wave filtering happens at read time
/// because the same GitHub issue can be listed again in another wave.
#[derive(Deserialize, Serialize)]
pub(crate) struct History {
    events: Vec<Event>,
    events_truncated: bool,
    applications: Vec<DateTime<Utc>>,
    applications_truncated: bool,
    // Only triage requests this projection. A legacy activity record can
    // still answer the historical part of an offline triage report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<triage::Snapshot>,
}

impl History {
    fn parse(repo: &str, node: &Value) -> Option<Self> {
        let timeline = &node["timelineItems"];
        let comments = &node["comments"];
        let incomplete = |connection: &Value| connection["pageInfo"]["hasPreviousPage"] != false;
        let mut events_truncated = incomplete(timeline);
        let mut events = Vec::new();
        for event in timeline["nodes"].as_array()? {
            let kind = match event["__typename"].as_str() {
                Some("AssignedEvent") => Kind::Assigned,
                Some("UnassignedEvent") => Kind::Unassigned,
                _ => {
                    events_truncated = true;
                    continue;
                }
            };
            let Some(at) = event["createdAt"].as_str().and_then(|s| s.parse().ok()) else {
                events_truncated = true;
                continue;
            };
            let login = event["assignee"]["login"]
                .as_str()
                .filter(|login| !login.trim().is_empty())
                .map(str::to_ascii_lowercase);
            events_truncated |= login.is_none();
            events.push(Event { at, kind, login });
        }
        // Stable order preserves GitHub's order for events in the same second.
        events.sort_by_key(|event| event.at);

        let mut applications_truncated = incomplete(comments) || !comments["nodes"].is_array();
        let mut applications = Vec::new();
        for node in comments["nodes"].as_array().into_iter().flatten() {
            let Some(comment) = graphql_comment(node) else {
                applications_truncated = true;
                continue;
            };
            if applications::applicant(&comment).is_some() {
                match comment.created_at {
                    Some(at) => applications.push(at),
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
            snapshot: triage::Snapshot::parse(repo, node),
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
                        Kind::Assigned => {
                            active.insert(login);
                        }
                        Kind::Unassigned => {
                            active.remove(login);
                        }
                    }
                }
                continue;
            }
            match event.kind {
                Kind::Assigned => {
                    first.get_or_insert(event.at);
                    summary.last_assignment_at = summary.last_assignment_at.max(Some(event.at));
                    reassigned |= revoked;
                }
                Kind::Unassigned => revoked = true,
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

/// Cache the assignment timeline and application dates of a GraphQL Issue
/// node with the same coverage rules as a live activity check.
pub fn cache_activity(
    store: &Store,
    repo: &str,
    number: u64,
    node: &Value,
    as_of: DateTime<Utc>,
) -> Result<()> {
    let history = History::parse(repo, node).context("missing GitHub assignment timeline")?;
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

fn fields(triage: bool) -> String {
    let assignments = format!(
        "timelineItems(last:{TIMELINE_EVENTS},itemTypes:[ASSIGNED_EVENT,UNASSIGNED_EVENT]){{pageInfo{{hasPreviousPage}} nodes{{__typename \
         ...on AssignedEvent{{createdAt assignee{{...on User{{login}}}}}} \
         ...on UnassignedEvent{{createdAt assignee{{...on User{{login}}}}}}}}}}"
    );
    if triage {
        return issue_fragment("url state isDraft reviewDecision", "links:", &assignments);
    }
    format!(
        "fragment S on Issue{{{assignments} \
         comments(last:{COMMENTS}){{pageInfo{{hasPreviousPage}} nodes{{createdAt body author{{__typename login}}}}}}}}"
    )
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
        self.collect_activity(store, (repo, numbers), window, freshness, now, None)
    }

    pub(super) fn collect_activity(
        &self,
        store: &Store,
        (repo, numbers): (&str, &[u64]),
        window: Range<DateTime<Utc>>,
        freshness: Freshness,
        now: DateTime<Utc>,
        mut observations: Option<&mut BTreeMap<u64, triage::Observation>>,
    ) -> Result<ActivityBatch> {
        ensure!(window.start < window.end, "invalid wave activity window");
        ensure!(window.start <= now, "wave activity window has not started");
        let repo = valid_repo(repo)?;
        let before = self.gateway.metrics().requests;
        let mut batch = ActivityBatch::default();
        let mut samples = Vec::new();
        let mut pending = Vec::new();
        let mut stale = 0;
        let numbers: BTreeSet<_> = numbers.iter().copied().collect();
        batch.summary.verified_issues = numbers.len();
        for number in numbers {
            let key = activity_key(&repo, number)?;
            let page = read_cache(store, &key)?
                .filter(|page| page.fetched_at >= window.start && page.fetched_at <= now);
            // A sample taken just before the wave ended can still be within
            // the TTL. It cannot establish what happened in the final gap.
            let as_of = page
                .as_ref()
                .map(|page| page.fetched_at)
                .filter(|at| now < window.end || *at >= window.end);
            let has_snapshot = page
                .as_ref()
                .is_some_and(|page| !page.body["snapshot"].is_null());
            let missing_snapshot = observations.is_some() && !has_snapshot;
            if freshness.allows_fetch(as_of, self.ttl, now)
                || (missing_snapshot && freshness != Freshness::Offline)
            {
                pending.push((number, key, has_snapshot));
            } else if let Some(page) = page {
                let history: History = serde_json::from_value(page.body)
                    .context("invalid cached assignment history")?;
                let (sample, row) = history.observe(&window, page.fetched_at, &mut batch.summary);
                samples.extend(sample);
                if let Some(rows) = &mut observations {
                    rows.insert(number, row);
                }
                batch.summary.cached_issues += 1;
                stale += usize::from(Freshness::Default.allows_fetch(as_of, self.ttl, now));
            }
        }

        for chunk in pending.chunks(BATCH_SIZE) {
            if let Some(reason) = self.halted.get() {
                batch.warnings.push(reason.clone());
                break;
            }
            let Some(token) = self.token.get_or_init(github_token) else {
                batch.warnings.push("GitHub assignment activity needs a token; set GITHUB_TOKEN or GH_TOKEN, or run 'gh auth login'".into());
                break;
            };
            let issues: Vec<_> = chunk
                .iter()
                .map(|(number, _, _)| (repo.as_str(), *number))
                .collect();
            // Refresh the richer projection in the same request if a prior
            // triage read populated it. A plain activity refresh must not
            // erase review evidence or redate an old snapshot.
            let rich = observations.is_some() || chunk.iter().any(|(_, _, saved)| *saved);
            let (body, aliases) = query_with_fields(&issues, &fields(rich));
            let request = GraphQlRequest {
                bearer_token: token.clone(),
                body: serde_json::to_vec(&body)?,
            };
            let body = match self.gateway.github_graphql::<Value>(&request) {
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
            if errors.iter().any(|error| {
                error["type"] == "RATE_LIMITED"
                    || error["message"]
                        .as_str()
                        .is_some_and(|s| s.to_ascii_lowercase().contains("rate limit"))
            }) {
                batch.warnings.push(
                    self.halted
                        .get_or_init(|| {
                            "GitHub's rate limit is used up; the activity check stopped".into()
                        })
                        .clone(),
                );
                break;
            }
            if let Some(error) = errors
                .iter()
                .find(|error| error["path"].as_array().is_none_or(|path| path.len() < 2))
            {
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
            for ((number, key, _), (_, alias)) in chunk.iter().zip(aliases) {
                if errors.iter().any(|error| error["path"][1] == alias) {
                    continue;
                }
                let Some(history) = History::parse(&repo, &repository[&alias]) else {
                    continue;
                };
                write_history(store, key, &history, now)?;
                let (sample, row) = history.observe(&window, now, &mut batch.summary);
                samples.extend(sample);
                if let Some(rows) = &mut observations {
                    rows.insert(*number, row);
                }
            }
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
            batch.warnings.push(format!(
                "incomplete GitHub activity or comments; counts may be lower bounds and timing excludes incomplete histories (latest {TIMELINE_EVENTS} assignment events and {COMMENTS} comments per issue)"
            ));
        }
        batch.partial = stale > 0 || summary.complete_issues < summary.verified_issues;
        Ok(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::tests::{graphql, scripted};
    use chrono::TimeDelta;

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
        let refresh = scripted(1, Some("fixture"), [response(1..2)])?;
        refresh
            .client
            .activity(&store, "o/r", &[1], wave.clone(), Freshness::Fresh, at(101))?;
        assert!(refresh.posted(0).0.contains("reviewDecision"));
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
            "unknown",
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
        assert!(query.contains("assignee{...on User{login}}"));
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
}
