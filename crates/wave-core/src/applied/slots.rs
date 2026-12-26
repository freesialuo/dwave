//! Estimate application slots from the records already read for `applied`.
//! Neither the public Wave issue nor GitHub exposes the personal dashboard.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Application, ORG_ASSIGNED_LIMIT, PENDING_LIMIT};

/// GitHub login in a Wave applicant or assignee record.
pub fn applicant_login(applicant: &Value) -> Option<&str> {
    applicant.as_str().or_else(|| {
        ["gitHubUsername", "githubUsername", "username", "login"]
            .into_iter()
            .find_map(|key| {
                applicant[key]
                    .as_str()
                    .or_else(|| applicant["user"][key].as_str())
            })
    })
}

/// Only an explicit cancellation recorded on the issue can be observed here.
pub fn cancelled(issue: &Value) -> bool {
    issue["state"].as_str().is_some_and(|state| {
        state.eq_ignore_ascii_case("cancelled") || state.eq_ignore_ascii_case("canceled")
    }) || issue["cancelledAt"].is_string()
        || issue["canceledAt"].is_string()
}

/// A separate estimate from the legacy open/assigned/closed classification.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Slot {
    pub waiting: Option<bool>,
    pub counts_toward_limit: Option<bool>,
    pub slot_reason: &'static str,
    /// An assignment still counts toward the organization cap after release.
    #[serde(skip)]
    assigned_in_window: bool,
}

impl Slot {
    /// A complete listing ruled this application out of the selected program.
    pub const NOT_IN_WAVE: Self = Self {
        waiting: Some(false),
        counts_toward_limit: Some(false),
        slot_reason: "not_in_wave",
        assigned_in_window: false,
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Owner {
    Unassigned,
    Mine,
    Other,
    Conflict,
    Unknown,
}

/// Compare the GitHub assignment, Wave applicant and mirrored assignees.
pub fn owner(app: &Application, login: &str, issue: &Value) -> Owner {
    let applicant = &issue["assignedApplicant"];
    let mirror = &issue["assignees"];
    let names = app
        .assignees
        .iter()
        .map(|name| Some(name.as_str()))
        .chain((!applicant.is_null()).then(|| applicant_login(applicant)))
        .chain(mirror.as_array().into_iter().flatten().map(applicant_login));
    let mut mine = false;
    let mut other = false;
    let mut opaque = !mirror.is_null() && !mirror.is_array();
    for name in names {
        match name {
            Some(name) if name.eq_ignore_ascii_case(login) => mine = true,
            Some(name) if !name.trim().is_empty() => other = true,
            _ => opaque = true,
        }
    }
    match (mine, other) {
        (true, true) => Owner::Conflict,
        _ if opaque => Owner::Unknown,
        (true, false) => Owner::Mine,
        (false, true) => Owner::Other,
        (false, false) if issue.get("assignedApplicant").is_some() => Owner::Unassigned,
        _ => Owner::Unknown,
    }
}

/// Compare assignment evidence before using Wave's exclusion flag. A false
/// flag also appears on issues assigned to other contributors.
pub fn slot(app: &Application, login: &str, issue: &Value) -> Slot {
    let owner = owner(app, login, issue);
    let mine = owner == Owner::Mine && app.applied_at.is_some() && !issue.is_null();
    let inactive = |reason| Slot {
        waiting: Some(false),
        counts_toward_limit: Some(false),
        slot_reason: reason,
        assigned_in_window: mine,
    };
    let unknown = |reason| Slot {
        waiting: None,
        counts_toward_limit: None,
        slot_reason: reason,
        assigned_in_window: mine,
    };
    if cancelled(issue) {
        return inactive("cancelled");
    }
    if issue["pointsEarned"].is_number() {
        return inactive("settled");
    }
    if issue["completedAt"].is_string()
        || !matches!(issue["resolvedInWave"], Value::Null | Value::Bool(false))
    {
        return inactive("completed");
    }
    let state = issue["state"].as_str().unwrap_or_default();
    if app.state.eq_ignore_ascii_case("closed") || state.eq_ignore_ascii_case("closed") {
        return inactive("closed");
    }
    let excluded = issue["excludedFromPendingApplicationLimit"].as_bool();
    if excluded == Some(true) {
        return inactive("excluded");
    }
    match owner {
        Owner::Other => return inactive("assigned_elsewhere"),
        Owner::Conflict => return unknown("conflict"),
        _ if app.applied_at.is_none() => return unknown("unverified"),
        _ if issue.is_null() => return unknown("missing_wave"),
        Owner::Unknown => return unknown("unknown_assignee"),
        _ => {}
    }
    if !app.state.eq_ignore_ascii_case("open") || !state.eq_ignore_ascii_case("open") {
        return unknown("unknown_state");
    }
    Slot {
        waiting: Some(!mine),
        counts_toward_limit: excluded.map(|excluded| !excluded),
        slot_reason: match (excluded, mine) {
            (None, _) => "unknown_exclusion",
            (_, true) => "assigned",
            (_, false) => "waiting",
        },
        assigned_in_window: mine,
    }
}

/// The visible rows can give a lower bound even when coverage is incomplete.
#[derive(Debug, Serialize)]
pub struct SlotSummary {
    /// Occupied by verified applications still awaiting assignment.
    pub waiting: u64,
    /// Occupied by active assignments, excluding completed or released work.
    pub assigned: u64,
    pub occupied: u64,
    pub unknown: u64,
    pub remaining: Option<u64>,
    pub limit: u64,
    #[serde(skip)]
    orgs: BTreeMap<String, u64>,
    #[serde(skip)]
    per_wave: bool,
}

/// Only request a remaining estimate for complete results in one active wave.
pub fn summarize_slots<'a>(
    rows: impl IntoIterator<Item = (&'a str, Slot)>,
    per_wave: bool,
    complete: bool,
) -> SlotSummary {
    let mut totals = SlotSummary {
        waiting: 0,
        assigned: 0,
        occupied: 0,
        unknown: 0,
        remaining: None,
        limit: PENDING_LIMIT,
        orgs: BTreeMap::new(),
        per_wave,
    };
    for (org, slot) in rows {
        if slot.assigned_in_window {
            *totals.orgs.entry(org.to_ascii_lowercase()).or_default() += 1;
        }
        match slot.counts_toward_limit {
            Some(true) => {
                totals.occupied += 1;
                if slot.waiting == Some(true) {
                    totals.waiting += 1;
                } else {
                    totals.assigned += 1;
                }
            }
            None => totals.unknown += 1,
            Some(false) => {}
        }
    }
    if per_wave && complete && totals.unknown == 0 {
        totals.remaining = Some(totals.limit.saturating_sub(totals.occupied));
    }
    totals
}

impl SlotSummary {
    /// Confirmed assignments across the entire selection, including releases.
    pub fn org_assigned(&self, org: &str) -> u64 {
        self.orgs
            .get(&org.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.per_wave {
            return warnings;
        }
        if self.occupied >= self.limit {
            warnings.push(format!(
                "estimated occupancy of {} application slots in the visible results reaches or exceeds the Drips limit of {}",
                self.occupied, self.limit
            ));
        }
        for (org, &count) in &self.orgs {
            if count >= ORG_ASSIGNED_LIMIT {
                warnings.push(format!(
                    "{org}: {count} issues assigned to you in the visible results reach or exceed the Drips limit of {ORG_ASSIGNED_LIMIT} per organization per wave"
                ));
            }
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn application(assignees: &[&str]) -> Application {
        Application {
            repo: "org/repo".into(),
            number: 1,
            title: String::new(),
            state: "open".into(),
            assignees: assignees.iter().map(|&name| name.to_owned()).collect(),
            url: None,
            updated_at: None,
            applied_at: Some("2026-12-01T00:00:00Z".parse().unwrap()),
        }
    }

    fn open_issue() -> Value {
        json!({
            "state": "open", "assignedApplicant": null, "assignees": [],
            "excludedFromPendingApplicationLimit": false
        })
    }

    #[test]
    fn reconcile_named_assignees_without_conflating_opaque_and_unassigned() {
        let app = application(&[]);
        let mut issue = open_issue();
        let waiting = slot(&app, "me", &issue);
        assert_eq!(waiting.waiting, Some(true));
        assert_eq!(waiting.counts_toward_limit, Some(true));
        issue["assignedApplicant"] = json!({"user": {"gitHubUsername": "Me"}});
        let assigned = slot(&app, "me", &issue);
        assert_eq!(assigned.waiting, Some(false));
        assert_eq!(assigned.counts_toward_limit, Some(true));
        let conflict = slot(&application(&["other"]), "me", &issue);
        assert_eq!(conflict.slot_reason, "conflict");
        assert_eq!(conflict.counts_toward_limit, None);
        issue["assignedApplicant"] = json!({"id":"opaque"});
        assert_eq!(slot(&app, "me", &issue).counts_toward_limit, None);
        issue["assignedApplicant"] = Value::Null;
        issue["assignees"] = json!([{"login":"other"}]);
        let theirs = slot(&application(&["other", "another"]), "me", &issue);
        assert_eq!(theirs.slot_reason, "assigned_elsewhere");
        assert_eq!(theirs.counts_toward_limit, Some(false));
        let conflict = slot(&application(&["me"]), "me", &issue);
        assert_eq!(conflict.counts_toward_limit, None);
        let totals = summarize_slots([("org", conflict)], true, true);
        assert_eq!(totals.org_assigned("org"), 0);
        assert_eq!(totals.remaining, None);
    }

    #[test]
    fn missing_evidence_never_creates_capacity_or_an_assignment() {
        let mut app = application(&[]);
        for (issue, reason) in [
            (Value::Null, "missing_wave"),
            (json!({"state":"open"}), "unknown_assignee"),
            (json!({"assignedApplicant":null}), "unknown_state"),
            (
                json!({"state":"open","assignedApplicant":null}),
                "unknown_exclusion",
            ),
        ] {
            let entry = slot(&app, "me", &issue);
            assert_eq!(entry.slot_reason, reason);
            assert_eq!(entry.counts_toward_limit, None);
        }
        app.applied_at = None;
        let mut issue = open_issue();
        issue["assignedApplicant"] = json!("me");
        let unchecked = slot(&app, "me", &issue);
        assert_eq!(unchecked.slot_reason, "unverified");
        let totals = summarize_slots([("org", unchecked)], true, true);
        assert_eq!((totals.unknown, totals.occupied), (1, 0));
        assert_eq!(totals.org_assigned("org"), 0);
        assert_eq!(totals.remaining, None);
    }

    #[test]
    fn released_or_finished_assignments_still_count_toward_the_org_limit() {
        let app = application(&["me"]);
        let rows = [
            ("Org", "pointsEarned", json!(0), "settled"),
            ("org", "completedAt", json!("2026-12-10"), "completed"),
            ("Org", "state", json!("closed"), "closed"),
            (
                "ORG",
                "excludedFromPendingApplicationLimit",
                json!(true),
                "excluded",
            ),
        ]
        .map(|(org, key, value, reason)| {
            let mut issue = open_issue();
            issue[key] = value;
            let entry = slot(&app, "me", &issue);
            assert_eq!(entry.slot_reason, reason);
            assert_eq!(entry.counts_toward_limit, Some(false));
            (org, entry)
        });
        let totals = summarize_slots(rows, true, true);
        assert_eq!(totals.org_assigned("Org"), 4);
        assert_eq!((totals.occupied, totals.assigned), (0, 0));
        assert_eq!(totals.warnings().len(), 1);
        assert!(summarize_slots(rows, false, true).warnings().is_empty());
        let mut issue = open_issue();
        issue["state"] = json!("CANCELLED");
        assert_eq!(slot(&app, "me", &issue).slot_reason, "cancelled");
        issue["state"] = json!("open");
        issue["resolvedInWave"] = json!({"waveNumber": 12});
        assert_eq!(slot(&app, "me", &issue).slot_reason, "completed");
    }

    #[test]
    fn only_complete_single_wave_results_estimate_remaining_slots() {
        let waiting = slot(&application(&[]), "me", &open_issue());
        let rows = [("org", waiting); 16];
        for (count, remaining, warnings) in [(14, 1, 0), (15, 0, 1), (16, 0, 1)] {
            let visible = rows[..count].iter().copied();
            let totals = summarize_slots(visible.clone(), true, true);
            assert_eq!(totals.remaining, Some(remaining));
            assert_eq!(totals.warnings().len(), warnings);
            let partial = summarize_slots(visible.clone(), true, false);
            assert_eq!(partial.remaining, None);
            let history = summarize_slots(visible, false, true);
            assert_eq!(history.remaining, None);
            assert!(history.warnings().is_empty());
        }
    }
}
