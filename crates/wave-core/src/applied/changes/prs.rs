//! GitHub PR observations have a separate opt-in baseline. A mention
//! conveys no evidence of resolution, even when its PR has merged.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{ChangeScan, Pending};
use crate::applied::Application;
use crate::engine::Freshness;
use crate::github::{GhIssueStatus, GhPr, GitHubClient};
use crate::store::Store;

#[derive(Default, Serialize)]
pub struct PrCoverage {
    checked: usize,
    unknown: usize,
    truncated: usize,
    seeded: bool,
    pub complete: bool,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Links {
    as_of: DateTime<Utc>,
    prs: BTreeMap<String, GhPr>,
}

pub(super) type PrHistory = BTreeMap<String, Links>;

#[derive(Default)]
pub(super) struct PrScan {
    pub coverage: PrCoverage,
    rows: BTreeMap<String, (String, u64, Links)>,
}

fn compare_status(
    matches: &mut BTreeMap<String, bool>,
    warnings: &mut Vec<String>,
    app: &Application,
    status: &GhIssueStatus,
) -> Option<Pending> {
    let names = |logins: &[String]| {
        logins
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect::<BTreeSet<_>>()
    };
    let conflict = if names(&status.assignees) != names(&app.assignees) {
        Some(Pending::new(
            app,
            "github_assignees_conflict",
            "GitHub issue status and GitHub search disagree on assignees",
        ))
    } else if super::state_conflict(app, &status.state) {
        Some(Pending::new(
            app,
            "github_state_conflict",
            "GitHub issue status and GitHub search disagree on the issue state",
        ))
    } else {
        None
    };
    let key = app.key();
    if let Some(item) = &conflict {
        warnings.push(item.warning(&key));
    }
    matches.insert(key, conflict.is_none());
    conflict
}

impl ChangeScan {
    /// Turning off PR tracking must not bypass contradictory evidence
    /// already in the cache. This never advances the PR baseline.
    pub fn check_cached_statuses(
        &mut self,
        store: &Store,
        github: &GitHubClient,
        now: DateTime<Utc>,
        warnings: &mut Vec<String>,
    ) {
        let Some(since) = self.search_as_of else {
            return;
        };
        self.rows.retain(|key, (app, ..)| {
            let conflict =
                match github.cached_status_since(store, &app.repo, app.number, since, now) {
                    Ok(Some(status)) => {
                        compare_status(&mut self.status_matches, warnings, app, &status)
                    }
                    Ok(None) => None,
                    Err(error) => {
                        warnings.push(format!(
                            "Cannot verify cached GitHub status for {key}: {error:#}"
                        ));
                        Some(Pending::new(
                            app,
                            "github_status_unknown",
                            "Cached GitHub status could not be verified",
                        ))
                    }
                };
            if let Some(conflict) = conflict {
                self.pending.insert(key.clone(), conflict);
                return false;
            }
            true
        });
    }

    /// Batch confirmed applications using the same budget and cache as
    /// issue checks. A PR failure does not invalidate slot observations.
    pub fn check_prs(
        &mut self,
        store: &Store,
        github: &GitHubClient,
        freshness: Freshness,
        ttl: Duration,
        now: DateTime<Utc>,
        warnings: &mut Vec<String>,
    ) {
        let scan = self.prs.insert(PrScan::default());
        let references: Vec<_> = self
            .rows
            .values()
            .map(|(app, ..)| Some((app.repo.clone(), app.number)))
            .collect();
        scan.coverage.checked = references.len();
        let batch = match github.statuses(store, &references, freshness, now) {
            Ok(batch) => batch,
            Err(error) => {
                warnings.push(format!("GitHub PR check failed: {error:#}"));
                scan.coverage.unknown = references.len();
                self.check_cached_statuses(store, github, now, warnings);
                return;
            }
        };
        let mut disagreements = Vec::new();
        for ((key, (app, ..)), result) in self.rows.iter().zip(batch.results) {
            warnings.extend(result.warnings.iter().cloned());
            let facts = result.observed().filter(|_| match freshness {
                // When the budget runs out a forced refresh may have
                // returned a still recent, but older, cached answer.
                Freshness::Fresh => result.as_of.is_some_and(|at| at >= now),
                Freshness::Offline => !Freshness::Default.allows_fetch(result.as_of, ttl, now),
                Freshness::Default => true,
            });
            if let Some(status) = facts.filter(|_| result.as_of >= self.search_as_of) {
                if let Some(item) = compare_status(&mut self.status_matches, warnings, app, status)
                {
                    self.pending.insert(key.clone(), item);
                    disagreements.push(key.clone());
                }
            }
            if facts.is_some_and(|status| status.truncated) {
                scan.coverage.truncated += 1;
                warnings.push(format!(
                    "GitHub PR history for {key} is truncated. Previous links are retained"
                ));
                continue;
            }
            let (Some(prs), Some(as_of)) =
                (facts.and_then(|status| status.prs.as_ref()), result.as_of)
            else {
                scan.coverage.unknown += 1;
                warnings.push(format!(
                    "GitHub PR history for {key} is unknown. Previous links are retained"
                ));
                continue;
            };
            if prs.iter().any(|pr| pr.closes.is_none() || !known_state(pr)) {
                scan.coverage.unknown += 1;
                warnings.push(format!(
                    "A PR state or closing relationship for {key} is unknown"
                ));
            }
            let prs = prs
                .iter()
                .map(|pr| (pr.url.to_ascii_lowercase(), pr.clone()))
                .collect();
            scan.rows.insert(
                key.clone(),
                (app.repo.clone(), app.number, Links { as_of, prs }),
            );
        }
        for key in disagreements {
            self.rows.remove(&key);
        }
    }
}

fn relation(pr: &GhPr) -> &'static str {
    match pr.closes {
        Some(true) => "closing",
        Some(false) => "mention",
        None => "unknown",
    }
}

fn known_state(pr: &GhPr) -> bool {
    matches!(pr.state.as_str(), "open" | "closed" | "merged")
}

impl PrScan {
    pub(super) fn record(
        self,
        history: &mut Option<PrHistory>,
        complete: bool,
        events: &mut Vec<Value>,
    ) -> PrCoverage {
        let mut coverage = self.coverage;
        coverage.complete = complete && coverage.unknown == 0 && coverage.truncated == 0;
        // Each issue gets its own first complete link set. A permanently
        // truncated timeline must not block tracking the other issues.
        let history = history.get_or_insert_with(BTreeMap::new);
        for (issue, (repo, number, current)) in self.rows {
            let Some(links) = history.get_mut(&issue) else {
                history.insert(issue, current);
                coverage.seeded = true;
                continue;
            };
            if links.as_of > current.as_of {
                coverage.unknown += 1;
                coverage.complete = false;
                continue;
            }
            links.as_of = current.as_of;
            // Absence alone never establishes an unlink. Save positive
            // changes independently for each URL and each known field.
            for (key, mut pr) in current.prs {
                let mut emit = |kind: &str, from: Value, to: Value| {
                    events.push(json!({
                        "type": kind, "repo": repo, "number": number, "url": pr.url,
                        "relation": relation(&pr), "state": pr.state, "from": from, "to": to,
                    }));
                };
                if let Some(old) = links.prs.get(&key) {
                    if matches!((old.closes, pr.closes), (Some(a), Some(b)) if a != b) {
                        emit(
                            "pr_relation_changed",
                            json!(relation(old)),
                            json!(relation(&pr)),
                        );
                    }
                    if known_state(old) && known_state(&pr) && old.state != pr.state {
                        emit("pr_state_changed", json!(old.state), json!(pr.state));
                    }
                    pr.closes = pr.closes.or(old.closes);
                    if !known_state(&pr) {
                        pr.state.clone_from(&old.state);
                    }
                } else {
                    emit("pr_linked", Value::Null, json!(relation(&pr)));
                }
                links.prs.insert(key, pr);
            }
        }
        coverage
    }
}
