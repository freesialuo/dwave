//! Compare reliable observations in one account's application window.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::slots::{owner, Owner};
use super::{applicant_login, Application, Slot};
use crate::engine::{WaveIssueLookup, WaveLookup};
use crate::store::Store;

mod prs;
use prs::{PrCoverage, PrHistory, PrScan};

#[derive(Deserialize, Serialize)]
struct Observation {
    owner: Owner,
    occupied: Option<bool>,
    wave_as_of: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
struct Unresolved {
    repo: String,
    number: u64,
    // Only initial members need silent first observations. A later application
    // must still produce its usual events once the evidence is reliable.
    initial: bool,
    needs_status: bool,
}

#[derive(Deserialize, Serialize)]
struct Baseline {
    search_as_of: DateTime<Utc>,
    applications: BTreeMap<String, Observation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, Unresolved>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    awaiting_first: bool,
    remaining: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prs: Option<PrHistory>,
}

pub(crate) fn valid_baseline(body: &str) -> bool {
    serde_json::from_str::<Baseline>(body).is_ok()
}

fn save_baseline(
    conn: &Connection,
    (program_id, wave_number, login): (&str, i64, &str),
    body: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO applied_baselines(program_id,wave_number,login,body) VALUES(?1,?2,?3,?4)
         ON CONFLICT(program_id,wave_number,login) DO UPDATE SET body=excluded.body",
        params![program_id, wave_number, login, body],
    )?;
    Ok(())
}

fn consistent_assignees(app: &Application, issue: &Value) -> bool {
    let github: BTreeSet<_> = app
        .assignees
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let wave: BTreeSet<_> = issue["assignees"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&issue["assignedApplicant"]])
        .filter_map(applicant_login)
        .map(str::to_ascii_lowercase)
        .collect();
    // An empty owner must be explicit on both sides. The slot projection
    // separately rejects opaque owner records and conflicting assignments.
    github == wave
        && (!wave.is_empty()
            || (issue.get("assignedApplicant") == Some(&Value::Null)
                && issue["assignees"].as_array().is_some_and(Vec::is_empty)))
}

fn state_conflict(app: &Application, state: &str) -> bool {
    (app.state.eq_ignore_ascii_case("open") && state.eq_ignore_ascii_case("closed"))
        || (app.state.eq_ignore_ascii_case("closed") && state.eq_ignore_ascii_case("open"))
}

struct Pending {
    repo: String,
    number: u64,
    reason: &'static str,
    explanation: &'static str,
}

impl Pending {
    fn warning(&self, key: &str) -> String {
        format!("{key} pending confirmation: {}", self.explanation)
    }

    fn new(app: &Application, reason: &'static str, explanation: &'static str) -> Self {
        Self {
            repo: app.repo.clone(),
            number: app.number,
            reason,
            explanation,
        }
    }
}

/// One run's evidence, before reading or changing the durable baseline.
#[derive(Default)]
pub struct ChangeScan {
    rows: BTreeMap<String, (Application, Observation, &'static str)>,
    scope_incomplete: bool,
    pending: BTreeMap<String, Pending>,
    status_matches: BTreeMap<String, bool>,
    seen: BTreeSet<String>,
    prs: Option<PrScan>,
    search_as_of: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub struct ApplicationChanges {
    pub seeded: bool,
    pub complete: bool,
    pub events: Vec<Value>,
    pub missing: usize,
    pub github: Option<PrCoverage>,
}

impl ChangeScan {
    /// `search_as_of` must be absent for a stale, failed or partial search:
    /// its rows may combine current and older evidence.
    pub fn new(complete: bool, search_as_of: Option<DateTime<Utc>>) -> Self {
        Self {
            scope_incomplete: !complete,
            search_as_of,
            ..Self::default()
        }
    }

    /// Issues in scope that lack reliable ownership or slot evidence.
    fn pending(&self, warnings: &mut Vec<String>) -> Vec<Value> {
        self.pending
            .iter()
            .map(|(key, item)| {
                // The GitHub checks already warn their direct Rust callers.
                if self.status_matches.get(key) != Some(&false) {
                    warnings.push(item.warning(key));
                }
                json!({"repo":item.repo, "number":item.number, "reason":item.reason})
            })
            .collect()
    }

    /// A known slot alone does not establish ownership. Even closed or
    /// excluded issues can have conflicting GitHub and Wave assignees.
    pub fn observe(
        &mut self,
        app: &Application,
        login: &str,
        detail: &WaveIssueLookup,
        slot: Slot,
        github_assignees_verified: bool,
    ) {
        if detail.how == WaveLookup::NotInWave {
            return;
        }
        let key = app.key();
        self.seen.insert(key.clone());
        let (Some(issue), Some(wave_as_of)) = (&detail.issue, detail.fetched_at) else {
            self.scope_incomplete = true;
            return;
        };
        if detail.fallback.is_some() || app.applied_at.is_none() {
            self.scope_incomplete = true;
            return;
        }
        let owner = owner(app, login, issue);
        let conflict = if !github_assignees_verified {
            Some((
                "github_assignees_unknown",
                "GitHub search did not verify the assignees",
            ))
        } else if !consistent_assignees(app, issue) {
            Some((
                "wave_assignees_conflict",
                "Wave and GitHub search do not agree on explicit assignees",
            ))
        } else if issue["state"]
            .as_str()
            .is_some_and(|state| state_conflict(app, state))
        {
            Some((
                "wave_state_conflict",
                "Wave and GitHub search disagree on the issue state",
            ))
        } else if matches!(owner, Owner::Conflict | Owner::Unknown) {
            Some((
                "ownership_unknown",
                "Wave and GitHub evidence does not identify a unique owner",
            ))
        } else {
            None
        };
        if let Some((reason, explanation)) = conflict {
            self.pending
                .insert(key, Pending::new(app, reason, explanation));
            return;
        }
        if slot.counts_toward_limit.is_none() {
            self.pending.insert(
                key.clone(),
                Pending::new(app, "slot_unknown", "Wave slot usage is unknown"),
            );
        }
        let observation = Observation {
            owner,
            occupied: slot.counts_toward_limit,
            wave_as_of,
        };
        self.rows
            .insert(key, (app.clone(), observation, slot.slot_reason));
    }

    // Remember unresolved members across missing search hits. A prior GitHub
    // discrepancy requires positive evidence before we can resume comparison.
    fn reconcile_pending(&mut self, baseline: &mut Baseline) {
        for (key, item) in &self.pending {
            baseline
                .pending
                .entry(key.clone())
                .or_insert_with(|| Unresolved {
                    repo: item.repo.clone(),
                    number: item.number,
                    initial: baseline.awaiting_first,
                    needs_status: false,
                });
        }
        for (key, prior) in &mut baseline.pending {
            if let Some(matches) = self.status_matches.get(key) {
                prior.needs_status = !matches;
            }
            if prior.needs_status {
                if let Some((app, ..)) = self.rows.remove(key) {
                    let item = Pending::new(
                        &app,
                        "github_status_unconfirmed",
                        "Earlier GitHub issue status disagreed with search. Retry with --github --fresh to confirm",
                    );
                    self.pending.insert(key.clone(), item);
                }
            }
            if !self.rows.contains_key(key) {
                self.pending.entry(key.clone()).or_insert_with(|| Pending {
                    repo: prior.repo.clone(),
                    number: prior.number,
                    reason: "missing_evidence",
                    explanation:
                        "No current application evidence to resolve the previous uncertainty",
                });
            }
        }
    }

    /// A missing row never frees a slot, even if the search reports it read every page.
    pub fn record(
        self,
        store: &mut Store,
        program_id: &str,
        wave_number: u64,
        login: &str,
        remaining: Option<u64>,
    ) -> Result<ApplicationChanges> {
        Ok(self
            .record_with_pending(
                store,
                program_id,
                wave_number,
                login,
                remaining,
                &mut Vec::new(),
            )?
            .0)
    }

    /// Record the same comparison as [Self::record] and report unresolved issues.
    pub fn record_with_pending(
        mut self,
        store: &mut Store,
        program_id: &str,
        wave_number: u64,
        login: &str,
        remaining: Option<u64>,
        warnings: &mut Vec<String>,
    ) -> Result<(ApplicationChanges, Vec<Value>)> {
        let Some(search_as_of) = self.search_as_of else {
            return Ok((ApplicationChanges::default(), self.pending(warnings)));
        };
        let login = login.to_ascii_lowercase();
        let wave_number = i64::try_from(wave_number).context("invalid wave number")?;
        let tx = store
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx.query_row(
            "SELECT body FROM applied_baselines WHERE program_id=?1 AND wave_number=?2 AND login=?3",
            params![program_id, wave_number, login],
            |row| row.get(0),
        ).optional()?;
        let mut baseline = match previous.as_deref() {
            Some(raw) => {
                serde_json::from_str::<Baseline>(raw).context("invalid application baseline")?
            }
            None => Baseline {
                search_as_of,
                applications: BTreeMap::new(),
                pending: BTreeMap::new(),
                awaiting_first: true,
                remaining: None,
                prs: None,
            },
        };
        if search_as_of < baseline.search_as_of {
            return Ok((ApplicationChanges::default(), self.pending(warnings)));
        }
        self.reconcile_pending(&mut baseline);
        let pending = self.pending(warnings);
        if baseline.awaiting_first && self.scope_incomplete {
            // Nothing is confirmed yet, but the next check must still know
            // which issues had conflicting or missing evidence.
            if !baseline.pending.is_empty() {
                baseline.search_as_of = search_as_of;
                let body = serde_json::to_string(&baseline)?;
                save_baseline(&tx, (program_id, wave_number, &login), &body)?;
                tx.commit()?;
            }
            return Ok((
                ApplicationChanges {
                    github: self.prs.map(|scan| scan.coverage),
                    ..Default::default()
                },
                pending,
            ));
        }
        baseline.search_as_of = search_as_of;
        // Persist even an entirely disputed first set, without calling it a
        // baseline or comparing unreliable observations on the next check.
        let has_confirmed = self.rows.keys().any(|key| !self.pending.contains_key(key));
        let seeded = baseline.awaiting_first && (self.pending.is_empty() || has_confirmed);
        if seeded {
            baseline.awaiting_first = false;
        } else if baseline.awaiting_first {
            self.rows.clear();
        }
        let missing = baseline
            .applications
            .keys()
            .chain(baseline.pending.keys())
            .filter(|key| !self.seen.contains(*key))
            .collect::<BTreeSet<_>>()
            .len();
        let mut complete = !self.scope_incomplete && self.pending.is_empty() && missing == 0;
        let mut events = Vec::new();
        for (key, (app, mut current, reason)) in self.rows {
            let old = baseline.applications.get(&key);
            if old.is_some_and(|old| old.wave_as_of > current.wave_as_of) {
                complete = false;
                continue;
            }
            let mut emit = |kind: &str, from: Value, to: Value| {
                events.push(json!({
                    "type": kind, "repo": app.repo, "number": app.number, "url": app.url,
                    "from": from, "to": to, "slot_reason": reason,
                }));
            };
            let previous_owner = old.map(|old| old.owner);
            let initializing = baseline.pending.get(&key).is_some_and(|item| item.initial);
            if !seeded && (!initializing || old.is_some()) && previous_owner != Some(current.owner)
            {
                match current.owner {
                    Owner::Mine => emit(
                        "assigned_to_you",
                        json!(previous_owner),
                        json!(current.owner),
                    ),
                    Owner::Other => emit(
                        "assigned_elsewhere",
                        json!(previous_owner),
                        json!(current.owner),
                    ),
                    Owner::Unassigned if previous_owner.is_some() => {
                        emit("unassigned", json!(previous_owner), json!(current.owner));
                    }
                    _ => {}
                }
            }
            let was_occupied = old.and_then(|old| old.occupied);
            if !seeded
                && !initializing
                && was_occupied.is_none()
                && current.occupied == Some(true)
                && current.owner == Owner::Unassigned
                && previous_owner.is_none_or(|old| old == Owner::Unassigned)
            {
                emit("first_observed_occupied", Value::Null, json!(true));
            }
            if let (Some(from), Some(to)) = (was_occupied, current.occupied) {
                if from != to {
                    emit(
                        if to { "slot_occupied" } else { "slot_released" },
                        json!(from),
                        json!(to),
                    );
                }
            }
            // Slot and assignment evidence can change independently.
            if current.occupied.is_some() {
                baseline.pending.remove(&key);
            }
            current.occupied = current.occupied.or(was_occupied);
            baseline.applications.insert(key, current);
        }
        if let Some(to) = remaining.filter(|_| complete) {
            if let Some(from) = baseline.remaining.filter(|from| *from != to) {
                events.push(json!({"type": "remaining_changed", "from": from, "to": to}));
            }
            baseline.remaining = Some(to);
        }
        let github = self
            .prs
            .map(|scan| scan.record(&mut baseline.prs, complete, &mut events));
        let body = serde_json::to_string(&baseline)?;
        if previous.as_ref() != Some(&body) {
            save_baseline(&tx, (program_id, wave_number, &login), &body)?;
        }
        tx.commit()?;
        Ok((
            ApplicationChanges {
                seeded,
                complete,
                events,
                missing,
                github,
            },
            pending,
        ))
    }
}
