//! Roll up the same observations used by reconciliation. Each issue enters
//! one repository, one organization and the wave total exactly once.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};
use wave_core::applied::{Application, Owner, Slot};

use super::{PointBucket, PointTotals};

#[derive(Default, Serialize)]
struct Counts {
    applications: usize,
    waiting: usize,
    assigned: usize,
    assigned_elsewhere: usize,
    completed_unconfirmed: usize,
    awarded: usize,
    uncertain: usize,
    points: PointTotals,
}

#[derive(Default)]
struct Organization {
    repos: BTreeMap<String, Counts>,
    total: Counts,
}

#[derive(Default)]
pub(super) struct Groups {
    orgs: BTreeMap<String, Organization>,
    total: Counts,
}

impl Groups {
    pub(super) fn observe(
        &mut self,
        app: &Application,
        owner: Owner,
        slot: Slot,
        record: &Value,
        issue: &Value,
        bucket: Option<PointBucket>,
    ) {
        let org = self.orgs.entry(app.org().to_ascii_lowercase()).or_default();
        let repo = org.repos.entry(app.repo.to_ascii_lowercase()).or_default();

        let awarded = record["reconciliation"] == "awarded";
        let completed = record["reconciliation"] == "completed_unconfirmed";
        // Reconciliation can confirm a Wave applicant even when the GitHub
        // assignees disagree. Keep that conflict visible in uncertain.
        let mine =
            owner == Owner::Mine || awarded || completed || record["reconciliation"] == "open";
        let elsewhere = owner == Owner::Other;
        let waiting = owner == Owner::Unassigned && slot.waiting == Some(true);
        let uncertain = matches!(owner, Owner::Conflict | Owner::Unknown)
            || (!waiting && !elsewhere && record["reconciliation"] == "ambiguous");
        for counts in [repo, &mut org.total, &mut self.total] {
            counts.applications += 1;
            counts.waiting += usize::from(waiting);
            counts.assigned += usize::from(mine);
            counts.assigned_elsewhere += usize::from(elsewhere);
            counts.completed_unconfirmed += usize::from(completed);
            counts.awarded += usize::from(awarded);
            counts.uncertain += usize::from(uncertain);
            counts
                .points
                .add(bucket, issue, record["weighted_points"].as_u64());
        }
    }

    pub(super) fn rows(self) -> Value {
        let mut rows = Vec::new();
        let mut push = |level: &str, org: Option<&str>, repo: Option<&str>, counts: Counts| {
            let mut row = json!(counts);
            row["level"] = json!(level);
            row["org"] = json!(org);
            row["repo"] = json!(repo);
            rows.push(row);
        };
        for (org, group) in self.orgs {
            for (repo, counts) in group.repos {
                push("repository", Some(&org), Some(&repo), counts);
            }
            push("organization", Some(&org), None, group.total);
        }
        push("wave", None, None, self.total);
        Value::Array(rows)
    }
}
