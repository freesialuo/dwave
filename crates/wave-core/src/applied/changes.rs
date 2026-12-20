//! Compare reliable observations in one account's application window.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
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
struct Baseline {
    search_as_of: DateTime<Utc>,
    applications: BTreeMap<String, Observation>,
    remaining: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prs: Option<PrHistory>,
}

pub(crate) fn valid_baseline(body: &str) -> bool {
    serde_json::from_str::<Baseline>(body).is_ok()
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

/// One run's evidence, before reading or changing the durable baseline.
#[derive(Default)]
pub struct ChangeScan {
    rows: BTreeMap<String, (Application, Observation, &'static str)>,
    uncertain: bool,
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
            uncertain: !complete,
            search_as_of,
            ..Self::default()
        }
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
            self.uncertain = true;
            return;
        };
        let owner = owner(app, login, issue);
        if detail.fallback.is_some()
            || app.applied_at.is_none()
            || !github_assignees_verified
            || !consistent_assignees(app, issue)
            || issue["state"]
                .as_str()
                .is_some_and(|state| state_conflict(app, state))
            || matches!(owner, Owner::Conflict | Owner::Unknown)
        {
            self.uncertain = true;
            return;
        }
        self.uncertain |= slot.counts_toward_limit.is_none();
        let observation = Observation {
            owner,
            occupied: slot.counts_toward_limit,
            wave_as_of,
        };
        self.rows
            .insert(key, (app.clone(), observation, slot.slot_reason));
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
        let Some(search_as_of) = self.search_as_of else {
            return Ok(ApplicationChanges::default());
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
        let seeded = previous.is_none();
        if seeded && self.uncertain {
            return Ok(ApplicationChanges {
                github: self.prs.map(|scan| scan.coverage),
                ..Default::default()
            });
        }
        let mut baseline = match previous.as_deref() {
            Some(raw) => {
                serde_json::from_str::<Baseline>(raw).context("invalid application baseline")?
            }
            None => Baseline {
                search_as_of,
                applications: BTreeMap::new(),
                remaining: None,
                prs: None,
            },
        };
        if search_as_of < baseline.search_as_of {
            return Ok(ApplicationChanges::default());
        }
        baseline.search_as_of = search_as_of;
        let missing = baseline
            .applications
            .keys()
            .filter(|key| !self.seen.contains(*key))
            .count();
        let mut complete = !self.uncertain && missing == 0;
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
            if !seeded && previous_owner != Some(current.owner) {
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
            tx.execute(
                "INSERT INTO applied_baselines(program_id,wave_number,login,body) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(program_id,wave_number,login) DO UPDATE SET body=excluded.body",
                params![program_id, wave_number, login, body],
            )?;
        }
        tx.commit()?;
        Ok(ApplicationChanges {
            seeded,
            complete,
            events,
            missing,
            github,
        })
    }
}
