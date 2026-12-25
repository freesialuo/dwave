//! Where GitHub disagrees with a Wave issue record.
//!
//! Wave data lags GitHub: a new assignee, pull request, closure, or Drips
//! application comment does not refresh the Wave issue. These reasons name
//! what a GitHub check saw that the Wave record does not show.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::filter::{assigned, has_pr, WAVE_HAS_PR_FIELD};
use crate::github::GhIssueStatus;

/// One way GitHub disagrees with Wave, as a stable reason code.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Drift {
    /// Wave shows no assignee and no assigned applicant, GitHub an assignee.
    Assignee,
    /// Wave has no PR link, but an open pull request claims the issue.
    Pr,
    /// Wave shows the issue open, GitHub closed.
    Closed,
    /// Wave reports no pending applications, but GitHub shows Drips
    /// application comments.
    Applications,
}

impl Drift {
    /// The reason in words, for human output.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Assignee => "assigned on GitHub, unassigned on Wave",
            Self::Pr => "open PR on GitHub, no Wave PR link",
            Self::Closed => "closed on GitHub, open on Wave",
            Self::Applications => "applicants on GitHub, none pending on Wave",
        }
    }
}

/// The reasons GitHub's `status` disagrees with the Wave record `issue`, in
/// a fixed order. A Wave field that is absent says nothing, so it never
/// disagrees, except a missing pending count, which Wave reports as 0.
/// Applications count only while Wave shows the issue open and unassigned.
pub fn wave_drift(issue: &Value, status: &GhIssueStatus) -> Vec<Drift> {
    let mut reasons = Vec::new();
    if assigned(issue) == Some(false) && !status.assignees.is_empty() {
        reasons.push(Drift::Assignee);
    }
    if has_pr(issue) == Some(false)
        && issue[WAVE_HAS_PR_FIELD] != true
        && status.claiming_pr().is_some()
    {
        reasons.push(Drift::Pr);
    }
    let wave_open = issue["state"]
        .as_str()
        .is_some_and(|state| state.eq_ignore_ascii_case("open"));
    if wave_open && !status.state.eq_ignore_ascii_case("open") {
        reasons.push(Drift::Closed);
    }
    let pending = issue["pendingApplicationsCount"].as_u64().unwrap_or(0);
    let applicants = status.applications.as_ref().map_or(0, |found| found.count);
    // Once Wave has assigned the issue or it is no longer open, a pending
    // count of 0 is no disagreement, whatever comments remain.
    let settled = assigned(issue) == Some(true) || !wave_open;
    if pending == 0 && applicants > 0 && !settled {
        reasons.push(Drift::Applications);
    }
    reasons
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::applications::GhApplications;
    use crate::github::GhPr;

    fn wave() -> Value {
        json!({
            "state": "open", "assignees": [], "assignedApplicant": null,
            "prLink": null, "pendingApplicationsCount": 0,
        })
    }

    fn applied(count: u64) -> Option<Box<GhApplications>> {
        Some(Box::new(GhApplications {
            count,
            applicants: (0..count).map(|n| format!("user{n}")).collect(),
            ..GhApplications::default()
        }))
    }

    #[test]
    fn agreeing_records_have_no_drift() {
        let free = GhIssueStatus::new("o/r", "open", [], []);
        assert!(wave_drift(&wave(), &free).is_empty());
        // Applications GitHub could not read are no disagreement either.
        assert_eq!(free.applications, None);
    }

    #[test]
    fn every_kind_of_lag_is_named_in_order() {
        let pull = GhPr::new("https://github.com/o/r/pull/9", "open", true, Some(true));
        let status = GhIssueStatus {
            applications: applied(2),
            ..GhIssueStatus::new("o/r", "closed", ["al".to_owned()], [pull])
        };
        assert_eq!(
            wave_drift(&wave(), &status),
            [
                Drift::Assignee,
                Drift::Pr,
                Drift::Closed,
                Drift::Applications
            ]
        );
        assert_eq!(serde_json::to_value(Drift::Pr).unwrap(), "pr");
        // Wave counts the PR, though its record shows no link.
        let mut hidden = wave();
        hidden[WAVE_HAS_PR_FIELD] = json!(true);
        assert!(!wave_drift(&hidden, &status).contains(&Drift::Pr));
    }

    #[test]
    fn what_wave_already_shows_is_no_drift() {
        let pull = GhPr::new("https://github.com/o/r/pull/9", "open", false, Some(true));
        let status = GhIssueStatus {
            applications: applied(1),
            ..GhIssueStatus::new("o/r", "open", ["al".to_owned()], [pull])
        };
        let mut known = wave();
        known["assignedApplicant"] = json!({"login": "al"});
        known["prLink"] = json!("https://github.com/o/r/pull/9");
        known["pendingApplicationsCount"] = json!(1);
        assert!(wave_drift(&known, &status).is_empty());
        // Fields Wave did not send say nothing about assignees or PRs.
        let bare = json!({"state": "open"});
        assert_eq!(wave_drift(&bare, &status), [Drift::Applications]);
        // Once Wave has assigned the issue or closed it, a pending count
        // of 0 is expected, and the applicants' comments stay behind.
        let mut taken = wave();
        taken["assignedApplicant"] = json!({"login": "al"});
        let free = GhIssueStatus {
            applications: applied(1),
            ..GhIssueStatus::new("o/r", "open", [], [])
        };
        assert!(wave_drift(&taken, &free).is_empty());
        let closed = json!({"state": "closed", "pendingApplicationsCount": 0});
        let gone = GhIssueStatus {
            applications: applied(1),
            ..GhIssueStatus::new("o/r", "closed", [], [])
        };
        assert!(wave_drift(&closed, &gone).is_empty());
    }

    #[test]
    fn a_pr_that_does_not_claim_the_issue_is_no_drift() {
        let elsewhere = GhPr::new("https://github.com/x/y/pull/3", "open", false, Some(false));
        let merged = GhPr::new("https://github.com/o/r/pull/4", "merged", false, Some(true));
        let status = GhIssueStatus::new("o/r", "open", [], [elsewhere, merged]);
        assert!(wave_drift(&wave(), &status).is_empty());
    }
}
