//! Review a selected wave's visible applications without projecting awards.

use serde_json::{json, Number, Value};
use wave_core::{
    applied::{applicant_login, cancelled, Application},
    engine::IssueReference,
    github::GhPr,
};

use super::{add_points, point_owner, resolved_elsewhere, wave_time, PointBucket};

pub(super) struct Reconciliation<'a> {
    wave: &'a Value,
    login: &'a str,
    reliable_search: bool,
    awarded: usize,
    completed_unconfirmed: usize,
    open: usize,
    ambiguous: usize,
    points_earned: Option<Number>,
}

impl<'a> Reconciliation<'a> {
    pub(super) fn new(wave: &'a Value, login: &'a str, reliable_search: bool) -> Self {
        Self {
            wave,
            login,
            reliable_search,
            awarded: 0,
            completed_unconfirmed: 0,
            open: 0,
            ambiguous: 0,
            points_earned: None,
        }
    }

    pub(super) fn observe(
        &mut self,
        app: &Application,
        issue: &Value,
        bucket: Option<PointBucket>,
        record: &mut Value,
        assignees_verified: bool,
    ) {
        // An application is evidence of interest only. Apply the same
        // ownership test to work awaiting an award as to numeric awards.
        let applicant = applicant_login(&issue["assignedApplicant"]);
        let resolved = &issue["resolvedInWave"];
        let (category, reason) = if !self.reliable_search {
            self.ambiguous("incomplete_search_or_schedule")
        } else if app.applied_at.is_none() {
            self.ambiguous("undated_application")
        } else if issue.is_null() {
            self.ambiguous("no_wave_issue")
        } else if !record["wave_refresh_fallback"].is_null() {
            self.ambiguous("wave_refresh_fallback")
        } else if resolved_elsewhere(resolved, self.wave) {
            self.ambiguous("resolved_elsewhere")
        } else if matches!(bucket, Some(PointBucket::Earned)) {
            self.awarded += 1;
            add_points(&mut self.points_earned, &issue["pointsEarned"]);
            ("awarded", "points_earned")
        } else if (!assignees_verified && issue["assignedApplicant"].is_null())
            || point_owner(app, self.login, issue, applicant) != Some(true)
        {
            self.ambiguous("ownership_unconfirmed")
        } else if cancelled(issue) {
            self.ambiguous("cancelled")
        } else if !issue["pointsEarned"].is_null() {
            self.ambiguous("invalid_award")
        } else if wave_time(&issue["completedAt"]).is_some()
            || resolved == true
            || resolved.as_u64().is_some()
            || resolved["waveNumber"].as_u64().is_some()
            || resolved["id"].as_str().is_some_and(|id| !id.is_empty())
        {
            self.completed_unconfirmed += 1;
            ("completed_unconfirmed", "wave_completion")
        } else if app.state.eq_ignore_ascii_case("open")
            && issue["state"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("open"))
            && issue["completedAt"].is_null()
            && matches!(resolved, Value::Null | Value::Bool(false))
        {
            self.open += 1;
            ("open", "assigned_open")
        } else {
            // A closed issue or a PR link alone does not establish completion.
            self.ambiguous("completion_unconfirmed")
        };
        record["reconciliation"] = json!(category);
        record["reconciliation_reason"] = json!(reason);
        // Older cached searches may lack a URL even for a known issue.
        let url = format!("https://github.com/{}/issues/{}", app.repo, app.number);
        record["evidence_url"] = json!(IssueReference::parse(&url).ok().map(|_| url));
        record["pr_url"] =
            json!(issue["prLink"]
                .as_str()
                .filter(|url| GhPr::new(*url, "unknown", false, None)
                    .reference()
                    .is_some()));
    }

    fn ambiguous(&mut self, reason: &'static str) -> (&'static str, &'static str) {
        self.ambiguous += 1;
        ("ambiguous", reason)
    }

    pub(super) fn summary(self) -> Value {
        json!({
            "wave_number": self.wave["waveNumber"],
            "awarded": self.awarded,
            "points_earned": self.points_earned,
            "completed_unconfirmed": self.completed_unconfirmed,
            "open": self.open,
            "ambiguous": self.ambiguous,
        })
    }
}
