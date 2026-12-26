//! Triage uses the same issue history as repository activity.
use super::*;
use crate::filter::{assigned, has_pr, wave_completed};
use std::ops::Range;

const DEADLINE_WINDOW_SECONDS: i64 = 24 * 60 * 60;

#[derive(Clone, Deserialize, Serialize)]
struct Pull {
    url: String,
    state: String,
    review: Option<String>,
    closes: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Snapshot {
    state: String,
    assignees: Vec<String>,
    prs: Vec<Pull>,
    truncated: bool,
}

impl Snapshot {
    pub(super) fn parse(repo: &str, node: &Value) -> Option<Self> {
        let links = node.get("links")?;
        let status = parse_issue(
            repo,
            &json!({
                "state":node["state"], "assignees":node["assignees"],
                "closedByPullRequestsReferences":node["closedByPullRequestsReferences"],
                "timelineItems":links,
            }),
        )?;
        // parse_issue handles disconnects and deduplication. Join decisions
        // to the surviving links only, without retaining the raw timeline.
        let mut decisions = BTreeMap::new();
        let closing = node["closedByPullRequestsReferences"]["nodes"].as_array()?;
        let linked = links["nodes"].as_array()?.iter().filter_map(|event| {
            match event["__typename"].as_str()? {
                "CrossReferencedEvent" => event.get("source"),
                "ConnectedEvent" => event.get("subject"),
                _ => None,
            }
        });
        for pr in linked.chain(closing) {
            if let Some(url) = pr["url"].as_str() {
                decisions.insert(url, pr);
            }
        }
        let mut prs = Vec::new();
        for pr in status.prs? {
            // A mention from another repository is not a claim on this issue.
            let (owner, number) = pr.reference()?;
            if valid_repo(owner).is_err()
                || number == 0
                || pr.url != format!("https://github.com/{owner}/pull/{number}")
            {
                return None;
            }
            if pr.closes != Some(true) && !owner.eq_ignore_ascii_case(repo) {
                continue;
            }
            let raw = decisions.get(pr.url.as_str())?;
            // GitHub answers null when the branch requires no review and none
            // decided. Only a field it left out is unread.
            let decision = raw.get("reviewDecision");
            let review = (pr.state == "open").then(|| {
                match (raw["isDraft"].as_bool(), decision) {
                    (Some(true), _) => "draft",
                    (Some(false), Some(Value::Null)) => "no_decision",
                    (Some(false), Some(value)) => match value.as_str() {
                        Some("CHANGES_REQUESTED") => "changes_requested",
                        Some("REVIEW_REQUIRED") => "review_required",
                        Some("APPROVED") => "approved",
                        _ => "unknown",
                    },
                    _ => "unknown",
                }
                .to_owned()
            });
            prs.push(Pull {
                url: pr.url,
                state: pr.state,
                review,
                closes: pr.closes == Some(true),
            });
        }
        Some(Self {
            state: status.state,
            assignees: status.assignees,
            prs,
            truncated: status.truncated,
        })
    }
}

pub(super) struct Observation {
    pub observed_at: DateTime<Utc>,
    pub carryover: Option<bool>,
    pub revoked: Option<bool>,
    pub reassigned: Option<bool>,
    pub first_assignment_at: Option<DateTime<Utc>>,
    pub first_application_at: Option<DateTime<Utc>>,
    pub prior: bool,
    pub later: bool,
    pub comments_complete: bool,
    pub timeline_complete: bool,
    pub snapshot: Option<Snapshot>,
}

/// The activity summary and the per-issue follow-up report for one wave.
pub struct TriageBatch {
    pub activity: activity::ActivityBatch,
    pub data: Value,
}

fn group(issue: &Value, snapshot: Option<&Snapshot>, applications: &str) -> &'static str {
    if wave_completed(issue) {
        return "completed";
    }
    let Some(github) = snapshot else {
        return "unknown";
    };
    if github.state == "closed" {
        return "closed_unconfirmed";
    }
    if github.state != "open"
        || issue["state"]
            .as_str()
            .is_some_and(|s| !s.eq_ignore_ascii_case("open"))
    {
        return "unknown";
    }
    let wave_pr = issue["prLink"]
        .as_str()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/'));
    if let Some(link) = wave_pr {
        if !github
            .prs
            .iter()
            .any(|pr| pr.url.eq_ignore_ascii_case(link))
        {
            return "unknown";
        }
    }
    if github.prs.iter().any(|pr| pr.state == "open") {
        return "open_pr";
    }
    if github.prs.iter().any(|pr| {
        pr.state == "merged"
            && (pr.closes || wave_pr.is_some_and(|link| pr.url.eq_ignore_ascii_case(link)))
    }) {
        return "merged_unclosed";
    }
    let taken = !github.assignees.is_empty();
    if github.truncated
        || github
            .prs
            .iter()
            .any(|pr| !matches!(pr.state.as_str(), "closed" | "merged"))
        || assigned(issue).is_some_and(|wave| wave != taken)
        || has_pr(issue) == Some(true) && github.prs.is_empty()
    {
        return "unknown";
    }
    if taken {
        return "assigned_no_pr";
    }
    match applications {
        "current" => "awaiting_assignment",
        "prior_only" => "prior_only",
        "applied_later" => "applied_later",
        "none" => "no_applications",
        _ => "unknown",
    }
}

#[cfg(test)]
#[test]
fn triage_distinguishes_a_wave_link_from_a_passing_mention() {
    let url = "https://github.com/o/r/pull/1";
    let snapshot = Snapshot {
        state: "open".into(),
        assignees: vec!["sam".into()],
        truncated: false,
        prs: vec![Pull {
            url: url.into(),
            state: "merged".into(),
            closes: false,
            review: None,
        }],
    };
    assert_eq!(
        group(&json!({"prLink":url}), Some(&snapshot), "current"),
        "merged_unclosed"
    );
    assert_eq!(
        group(&json!({}), Some(&snapshot), "current"),
        "assigned_no_pr"
    );
}

impl GitHubClient {
    /// Follow up on distinct Wave issues keyed by verified GitHub number.
    /// Status and PRs are snapshots, even when the selected wave has ended.
    /// Application and assignment dates are scoped to [start, end).
    pub fn triage(
        &self,
        store: &Store,
        repo: &str,
        issues: &BTreeMap<u64, Value>,
        window: Range<DateTime<Utc>>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<TriageBatch> {
        let numbers: Vec<_> = issues.keys().copied().collect();
        let mut observations = BTreeMap::new();
        let mut activity = self.collect_activity(
            store,
            (repo, &numbers),
            window.clone(),
            freshness,
            now,
            activity::Projection::Triage(&mut observations),
        )?;
        let remaining = window.end - now;
        let soon =
            now < window.end && remaining <= chrono::TimeDelta::seconds(DEADLINE_WINDOW_SECONDS);
        let mut counts = BTreeMap::<_, usize>::new();
        let mut rows = Vec::new();
        let mut due = 0;
        let mut incomplete = 0;
        for (&number, issue) in issues {
            let history = observations.get(&number);
            let github = history.and_then(|h| h.snapshot.as_ref());
            let applications = match history {
                // A truncated window proves positive observations only.
                Some(h) if h.first_application_at.is_some() => "current",
                Some(h) if !h.comments_complete => "unknown",
                // Someone may still be waiting, whoever applied before.
                Some(h) if h.later => "applied_later",
                Some(h) if h.prior => "prior_only",
                Some(_) => "none",
                None => "unknown",
            };
            let group = group(issue, github, applications);
            *counts.entry(group).or_default() += 1;
            let due_soon = soon && !matches!(group, "completed" | "closed_unconfirmed" | "unknown");
            due += usize::from(due_soon);
            let wait = history
                .filter(|_| group == "awaiting_assignment")
                .and_then(|h| {
                    Some((h.observed_at.min(window.end) - h.first_application_at?).num_seconds())
                });
            let links_complete = github.is_some_and(|gh| !gh.truncated);
            let review_unknown = github.is_some_and(|gh| {
                gh.prs
                    .iter()
                    .any(|pr| pr.review.as_deref() == Some("unknown"))
            });
            if history.is_some() && (!links_complete || review_unknown || group == "unknown") {
                incomplete += 1;
            }
            rows.push(json!({
                "id": issue["id"], "number":number, "title":issue["title"].as_str(),
                "group":group,
                "github_url":format!("https://github.com/{repo}/issues/{number}"),
                "wave_state":issue["state"], "wave_completed":wave_completed(issue),
                "wave_assigned":assigned(issue), "wave_has_pr":has_pr(issue),
                "wave_pr_link":issue["prLink"].as_str(),
                "github_state":github.map(|gh| &gh.state),
                "assignees":github.map(|gh| &gh.assignees),
                "prs":github.map(|gh| &gh.prs), "links_complete":links_complete,
                "applications":applications,
                "first_application_at":history.and_then(|h| h.first_application_at),
                "first_assignment_at":history.and_then(|h| h.first_assignment_at),
                "wait_seconds":wait, "due_soon":due_soon,
                "carryover":history.and_then(|h|h.carryover),
                "revoked":history.and_then(|h|h.revoked),
                "reassigned":history.and_then(|h|h.reassigned),
                "comments_complete":history.is_some_and(|h|h.comments_complete),
                "timeline_complete":history.is_some_and(|h|h.timeline_complete),
                "observed_at":history.map(|h|h.observed_at),
            }));
        }
        if incomplete > 0 {
            activity.partial = true;
            activity.warnings.push(format!(
                "missing or conflicting status, PR links or review decisions for {incomplete} issue(s); check GitHub or refresh with --fresh"
            ));
        }
        let data = json!({
            "issues":rows, "counts":counts, "due_soon":due,
            "seconds_remaining":remaining.num_seconds().max(0),
            "ended":now >= window.end, "deadline_window_seconds":DEADLINE_WINDOW_SECONDS,
        });
        Ok(TriageBatch { activity, data })
    }
}
