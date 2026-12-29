use std::time::Duration;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

use crate::engine::Freshness;
use crate::filter::is_present;
use crate::github::{issue_reference, GhIssueStatus, GitHubClient, GitHubResult};
use crate::source::{BudgetExhausted, WaveSource};
use crate::store::{record_id, Cached, Store};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WatchEntry {
    pub issue_id: String,
    pub note: Option<String>,
    pub added_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub present: bool,
    pub wave_as_of: DateTime<Utc>,
    pub pending_applications_count: Option<u64>,
    pub assigned_applicant: Option<Value>,
    pub assignees: Vec<Value>,
    pub pr_link: Option<String>,
    pub state: Option<String>,
    pub points: Option<Number>,
    pub github: Option<GhIssueStatus>,
    pub github_as_of: Option<DateTime<Utc>>,
}

impl Snapshot {
    fn from_issue(issue: Option<&Value>, wave_as_of: DateTime<Utc>) -> Self {
        let field = |key: &str| issue.and_then(|issue| issue.get(key));
        let text = |key: &str| field(key).and_then(Value::as_str).map(str::to_owned);
        let mut assignees = field("assignees")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assignees.sort_by_cached_key(Value::to_string);
        assignees.dedup();
        Self {
            present: issue.is_some(),
            wave_as_of,
            pending_applications_count: field("pendingApplicationsCount").and_then(Value::as_u64),
            assigned_applicant: field("assignedApplicant")
                .filter(|value| is_present(value))
                .cloned(),
            assignees,
            pr_link: text("prLink").filter(|link| !link.is_empty()),
            state: text("state"),
            points: field("points").and_then(Value::as_number).cloned(),
            github: None,
            github_as_of: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChangeEvent {
    pub issue_id: String,
    pub taken_at: DateTime<Utc>,
    #[serde(flatten)]
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChangeKind {
    ApplicationsChanged {
        from: Option<u64>,
        to: Option<u64>,
    },
    Assigned {
        who: Value,
    },
    Unassigned,
    AssigneesChanged {
        from: Vec<Value>,
        to: Vec<Value>,
    },
    PrLinked {
        url: String,
    },
    PrUnlinked {
        url: String,
    },
    StateChanged {
        from: Option<String>,
        to: Option<String>,
    },
    PointsChanged {
        from: Option<Number>,
        to: Option<Number>,
    },
    #[serde(rename = "github_changed")]
    GitHubChanged {
        from: GhIssueStatus,
        to: GhIssueStatus,
    },
    Disappeared,
    Reappeared,
}

#[derive(Debug, Default, Serialize)]
pub struct WatchCheck {
    pub changes: Vec<ChangeEvent>,
    pub warnings: Vec<String>,
    pub partial: bool,
    pub as_of: Option<DateTime<Utc>>,
}

impl WatchCheck {
    fn warn(&mut self, warning: String) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn observe(&mut self, as_of: DateTime<Utc>) {
        self.as_of = Some(self.as_of.map_or(as_of, |time| time.min(as_of)));
    }
}

#[derive(Debug, Serialize)]
pub struct WatchLogEntry {
    pub issue_id: String,
    pub taken_at: DateTime<Utc>,
    pub snapshot: Snapshot,
    pub changes: Vec<ChangeEvent>,
}

pub struct Watcher<'a> {
    store: &'a mut Store,
    source: &'a dyn WaveSource,
    now: DateTime<Utc>,
    issue_ttl: Duration,
    freshness: Freshness,
}

impl<'a> Watcher<'a> {
    pub fn new(
        store: &'a mut Store,
        source: &'a dyn WaveSource,
        now: DateTime<Utc>,
        issue_ttl: Duration,
        freshness: Freshness,
    ) -> Self {
        Self {
            store,
            source,
            now,
            issue_ttl,
            freshness,
        }
    }

    pub fn check(&mut self, github: Option<&GitHubClient>) -> Result<WatchCheck> {
        let mut result = WatchCheck::default();
        // The issues Wave answered for, each with its observation time.
        let mut observed = Vec::new();
        for entry in self.store.watchlist()? {
            let id = &entry.issue_id;
            let mut cached = self.store.cached_watch_observation(id)?;
            // A listing can update the shared cache without refreshing
            // the single-issue endpoint. Only watch checks reset its TTL.
            let watched_at = cached.as_ref().map(|issue| issue.fetched_at);
            if self
                .freshness
                .allows_fetch(watched_at, self.issue_ttl, self.now)
            {
                let issue = match self.source.issue(id) {
                    Ok(issue) => issue,
                    Err(error) => {
                        result.partial = true;
                        if error.downcast_ref::<BudgetExhausted>().is_some() {
                            result.warn("watch request budget exhausted".to_string());
                        } else {
                            result.warn(format!("unable to refresh watched issue {id}: {error}"));
                        }
                        continue;
                    }
                };
                if let Some(issue) = &issue {
                    ensure!(
                        issue["id"].as_str().is_some_and(|actual| actual == id
                            || (crate::engine::is_uuid(id) && actual.eq_ignore_ascii_case(id))),
                        "Wave returned a different issue for {id}"
                    );
                    self.store.upsert_issue(issue, self.now)?;
                } else {
                    self.store.set_issue_missing(id, self.now)?;
                }
                self.store
                    .record_watch_observation(id, issue.as_ref(), self.now)?;
                cached = self.store.cached_watch_observation(id)?;
                if cached.is_none() {
                    // The user removed this issue while the request was in flight.
                    continue;
                }
            } else if let Some(shared) = self.store.cached_issue_status(id)? {
                if watched_at.is_none_or(|time| shared.fetched_at > time) {
                    cached = Some(shared);
                }
            }
            let Some(cached) = cached else {
                result.partial = true;
                result.warn(format!("no cached observation for watched issue {id}"));
                continue;
            };
            let (issue, as_of) = (cached.data, cached.fetched_at);
            if self.freshness == Freshness::Offline
                && Freshness::Default.allows_fetch(Some(as_of), self.issue_ttl, self.now)
            {
                result.warn(format!("using stale Wave cache for {id} from {as_of}"));
            }
            result.observe(as_of);
            observed.push((entry.issue_id, issue, as_of));
        }

        // Every watched issue Wave still lists shares one batched GitHub check.
        let mut enriched: Vec<Option<GitHubResult>> = Vec::new();
        enriched.resize_with(observed.len(), || None);
        if let Some(github) = github {
            let listed: Vec<_> = observed
                .iter()
                .enumerate()
                .filter_map(|(index, (_, issue, _))| Some((index, issue.as_ref()?)))
                .collect();
            let references: Vec<_> = listed
                .iter()
                .map(|(_, issue)| issue_reference(issue))
                .collect();
            match github.statuses(self.store, &references, self.freshness, self.now) {
                Ok(batch) => {
                    for ((index, _), status) in listed.into_iter().zip(batch.results) {
                        enriched[index] = Some(status);
                    }
                }
                Err(error) if !listed.is_empty() => {
                    result.partial = true;
                    result.warn(format!(
                        "GitHub enrichment failed for watched issues: {error}"
                    ));
                }
                Err(_) => {}
            }
        }
        for ((id, issue, as_of), enriched) in observed.into_iter().zip(enriched) {
            let mut snapshot = Snapshot::from_issue(issue.as_ref(), as_of);
            if let Some(enriched) = enriched {
                // What GitHub confirmed is recorded even when it leaves the
                // verdict open; only a check that failed changes nothing.
                if let Some(status) = enriched.observed() {
                    snapshot.github = Some(status.clone());
                    snapshot.github_as_of = enriched.as_of;
                    if let Some(as_of) = enriched.as_of {
                        result.observe(as_of);
                    }
                }
                result.partial |= enriched.partial;
                for warning in enriched.warnings {
                    result.warn(warning);
                }
            }
            result
                .changes
                .extend(self.store.record_watch_snapshot(&id, self.now, snapshot)?);
        }
        Ok(result)
    }
}

impl Store {
    /// Resolve a cached identity for a watch operation, even after the issue disappears.
    pub fn cached_watch_reference(
        &self,
        program: &str,
        repo: &str,
        number: u64,
    ) -> Result<Option<String>> {
        let Some(program) = self.cached_program(&program.to_ascii_lowercase())? else {
            return Ok(None);
        };
        self.cached_issue_reference(record_id(&program.data)?, repo, number)
    }

    fn cached_watch_observation(&self, id: &str) -> Result<Option<Cached<Option<Value>>>> {
        let row = self
            .conn
            .query_row(
                "SELECT raw_json, fetched_at FROM watch_observations WHERE issue_id=?1",
                [id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        row.map(|(raw, millis)| {
            Ok(Cached {
                data: raw.as_deref().map(serde_json::from_str).transpose()?,
                fetched_at: DateTime::from_timestamp_millis(millis)
                    .context("invalid watch observation timestamp")?,
            })
        })
        .transpose()
    }

    fn record_watch_observation(
        &self,
        id: &str,
        issue: Option<&Value>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO watch_observations(issue_id,raw_json,fetched_at)
             SELECT ?1,?2,?3 WHERE EXISTS (SELECT 1 FROM watchlist WHERE issue_id=?1)
             ON CONFLICT(issue_id) DO UPDATE SET raw_json=excluded.raw_json,fetched_at=excluded.fetched_at
             WHERE excluded.fetched_at>=watch_observations.fetched_at",
            params![id, issue.map(serde_json::to_string).transpose()?, now.timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn watch_add(&self, id: &str, note: Option<&str>, now: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO watchlist(issue_id,note,added_at) VALUES(
             coalesce((SELECT issue_id FROM watchlist WHERE ?4 AND issue_id=?1 COLLATE NOCASE LIMIT 1),?1),?2,?3)
             ON CONFLICT(issue_id) DO UPDATE SET note=COALESCE(excluded.note,watchlist.note)",
            params![id, note, db_time(now), crate::engine::is_uuid(id)],
        )?;
        Ok(())
    }

    pub fn watch_remove(&self, id: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM watchlist WHERE issue_id=?1 OR (?2 AND issue_id=?1 COLLATE NOCASE)",
            params![id, crate::engine::is_uuid(id)],
        )? > 0)
    }

    pub fn watchlist(&self) -> Result<Vec<WatchEntry>> {
        let mut query = self
            .conn
            .prepare("SELECT issue_id,note,added_at FROM watchlist ORDER BY added_at,issue_id")?;
        let rows = query.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?))
        })?;
        rows.map(|row| {
            let (issue_id, note, added_at) = row?;
            Ok(WatchEntry {
                issue_id,
                note,
                added_at: added_at.parse().context("invalid watchlist timestamp")?,
            })
        })
        .collect()
    }

    pub fn watch_log(
        &self,
        id: Option<&str>,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<WatchLogEntry>> {
        let mut query = self.conn.prepare(
            "SELECT s.issue_id,s.taken_at,s.data,
                    (SELECT p.data FROM snapshots p
                     WHERE p.issue_id=s.issue_id AND p.id<s.id ORDER BY p.id DESC LIMIT 1)
             FROM snapshots s
             WHERE (?1 IS NULL OR s.issue_id=?1 OR (?3 AND s.issue_id=?1 COLLATE NOCASE)) AND (?2 IS NULL OR s.taken_at>=?2)
             ORDER BY s.id DESC",
        )?;
        let rows = query.query_map(
            params![
                id,
                since.map(db_time),
                id.is_some_and(crate::engine::is_uuid)
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )?;
        rows.map(|row| {
            let (issue_id, taken_at, current, previous) = row?;
            let taken_at = taken_at.parse().context("invalid snapshot timestamp")?;
            let snapshot = read_snapshot(&current)?;
            let previous = previous.as_deref().map(read_snapshot).transpose()?;
            let changes = events(&issue_id, taken_at, previous.as_ref(), &snapshot);
            Ok(WatchLogEntry {
                issue_id,
                taken_at,
                snapshot,
                changes,
            })
        })
        .collect()
    }

    fn record_watch_snapshot(
        &mut self,
        id: &str,
        now: DateTime<Utc>,
        mut snapshot: Snapshot,
    ) -> Result<Vec<ChangeEvent>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let still_watched: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM watchlist WHERE issue_id=?1)",
            [id],
            |row| row.get(0),
        )?;
        if !still_watched {
            return Ok(Vec::new());
        }
        let previous = tx
            .query_row(
                "SELECT taken_at,data FROM snapshots WHERE issue_id=?1 ORDER BY id DESC LIMIT 1",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let previous = previous
            .map(|(taken_at, data)| {
                Ok::<_, anyhow::Error>((taken_at.parse::<DateTime<Utc>>()?, read_snapshot(&data)?))
            })
            .transpose()?;
        let previous = if let Some((taken_at, previous)) = &previous {
            if *taken_at > now || previous.wave_as_of > snapshot.wave_as_of {
                return Ok(Vec::new());
            }
            if previous.github_as_of > snapshot.github_as_of {
                snapshot.github.clone_from(&previous.github);
                snapshot.github_as_of = previous.github_as_of;
            }
            if previous == &snapshot {
                return Ok(Vec::new());
            }
            Some(previous)
        } else {
            None
        };
        let changes = events(id, now, previous, &snapshot);
        tx.execute(
            "INSERT INTO snapshots(issue_id,taken_at,data) VALUES(?1,?2,?3)",
            params![id, db_time(now), serde_json::to_string(&snapshot)?],
        )?;
        tx.commit()?;
        Ok(changes)
    }
}

fn db_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn read_snapshot(data: &str) -> Result<Snapshot> {
    serde_json::from_str(data).context("invalid watch snapshot")
}

fn events(
    id: &str,
    taken_at: DateTime<Utc>,
    previous: Option<&Snapshot>,
    current: &Snapshot,
) -> Vec<ChangeEvent> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    let mut changes = Vec::new();
    let mut push = |kind| {
        changes.push(ChangeEvent {
            issue_id: id.to_owned(),
            taken_at,
            kind,
        })
    };
    match (previous.present, current.present) {
        (true, false) => push(ChangeKind::Disappeared),
        (false, true) => push(ChangeKind::Reappeared),
        _ => {}
    }
    if !previous.present || !current.present {
        return changes;
    }
    if previous.pending_applications_count != current.pending_applications_count {
        push(ChangeKind::ApplicationsChanged {
            from: previous.pending_applications_count,
            to: current.pending_applications_count,
        });
    }
    if previous.assigned_applicant != current.assigned_applicant {
        match &current.assigned_applicant {
            Some(who) => push(ChangeKind::Assigned { who: who.clone() }),
            None => push(ChangeKind::Unassigned),
        }
    }
    if previous.assignees != current.assignees {
        push(ChangeKind::AssigneesChanged {
            from: previous.assignees.clone(),
            to: current.assignees.clone(),
        });
    }
    if previous.pr_link != current.pr_link {
        match (&previous.pr_link, &current.pr_link) {
            (_, Some(url)) => push(ChangeKind::PrLinked { url: url.clone() }),
            (Some(url), None) => push(ChangeKind::PrUnlinked { url: url.clone() }),
            (None, None) => {}
        }
    }
    if previous.state != current.state {
        push(ChangeKind::StateChanged {
            from: previous.state.clone(),
            to: current.state.clone(),
        });
    }
    if previous.points != current.points {
        push(ChangeKind::PointsChanged {
            from: previous.points.clone(),
            to: current.points.clone(),
        });
    }
    match (&previous.github, &current.github) {
        (Some(from), Some(to)) if from.differs_from(to) => push(ChangeKind::GitHubChanged {
            from: from.clone(),
            to: to.clone(),
        }),
        _ => {}
    }
    changes
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::Arc;

    use chrono::TimeDelta;
    use serde_json::json;

    use super::*;
    use crate::gateway::{Gateway, HostPolicy};
    use crate::github::{cache_status, GhPr};
    use crate::source::{Issue, Page, Program, RemoteQuery, Wave};

    const ID: &str = "12fd5c8a-7fbe-4875-988e-6486ac9d7848";
    const TTL: Duration = Duration::from_secs(300);

    struct Fixture(RefCell<VecDeque<Result<Option<Issue>>>>);

    impl WaveSource for Fixture {
        fn issue(&self, id: &str) -> Result<Option<Issue>> {
            assert_eq!(id, ID);
            self.0
                .borrow_mut()
                .pop_front()
                .expect("unexpected Wave request")
        }

        fn program(&self, _: &str) -> Result<Program> {
            panic!("watch uses the single-issue endpoint")
        }

        fn waves(&self, _: &str, _: u32) -> Result<Vec<Wave>> {
            panic!("watch uses the single-issue endpoint")
        }

        fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> Result<Page<Issue>> {
            panic!("watch uses the single-issue endpoint")
        }
    }

    fn now() -> DateTime<Utc> {
        "2026-11-24T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn fractional_point_changes_retain_the_numeric_scores() -> Result<()> {
        let mut store = Store::memory()?;
        let source = Fixture(RefCell::new(VecDeque::new()));
        store.watch_add(ID, None, now())?;
        for (i, (points, previous)) in [
            (json!(7.5), None),
            (json!(8.5), Some(json!(7.5))),
            (json!(9), Some(json!(8.5))),
        ]
        .into_iter()
        .enumerate()
        {
            let at = now() + TimeDelta::seconds(i as i64);
            let row = json!({"id": ID, "points": points});
            assert_eq!(
                serde_json::to_value(crate::Issue::try_from(&row)?)?["points"],
                points
            );
            store.upsert_issue(&row, at)?;
            let result =
                Watcher::new(&mut store, &source, at, TTL, Freshness::Offline).check(None)?;
            if let Some(from) = previous {
                let events = serde_json::to_value(&result.changes)?;
                assert_eq!(result.changes.len(), 1);
                assert_eq!(events[0]["from"], from);
                assert_eq!(events[0]["to"], points);
            } else {
                assert!(result.changes.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn watch_uses_ttl_and_logs_real_transitions_once() -> Result<()> {
        let mut store = Store::memory()?;
        let source = Fixture(RefCell::new(VecDeque::from([
            Ok(Some(json!({
                "id": ID, "pendingApplicationsCount": 0, "assignedApplicant": null,
                "assignees": [], "prLink": null, "state": "open", "points": 100,
            }))),
            Ok(Some(json!({
                "id": ID, "pendingApplicationsCount": 2, "assignedApplicant": {"id": "alice"},
                "assignees": ["alice"], "prLink": "https://github.com/o/r/pull/2",
                "state": "in_progress", "points": 250,
            }))),
            Err(BudgetExhausted.into()),
            Ok(None),
        ])));
        let start = now() + TimeDelta::nanoseconds(123_456);
        store.watch_add(ID, Some("candidate"), start)?;
        store.watch_add(ID, None, start + TimeDelta::seconds(1))?;
        assert_eq!(store.watchlist()?[0].note.as_deref(), Some("candidate"));
        assert_eq!(store.watchlist()?[0].added_at, start);

        let baseline =
            Watcher::new(&mut store, &source, start, TTL, Freshness::Default).check(None)?;
        assert!(baseline.changes.is_empty());
        let stored_at = store.cached_issue_status(ID)?.unwrap().fetched_at;
        assert_eq!(baseline.as_of, Some(stored_at));
        let within_ttl = start + TimeDelta::seconds(299);
        let cached =
            Watcher::new(&mut store, &source, within_ttl, TTL, Freshness::Default).check(None)?;
        assert_eq!(cached.as_of, Some(stored_at));
        assert!(cached.changes.is_empty());
        assert_eq!(source.0.borrow().len(), 3);

        let expiry = start + TimeDelta::seconds(301);
        let changed =
            Watcher::new(&mut store, &source, expiry, TTL, Freshness::Default).check(None)?;
        let changes = changed
            .changes
            .iter()
            .map(|event| &event.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            changes,
            vec![
                &ChangeKind::ApplicationsChanged {
                    from: Some(0),
                    to: Some(2)
                },
                &ChangeKind::Assigned {
                    who: json!({"id": "alice"})
                },
                &ChangeKind::AssigneesChanged {
                    from: vec![],
                    to: vec![json!("alice")]
                },
                &ChangeKind::PrLinked {
                    url: "https://github.com/o/r/pull/2".into()
                },
                &ChangeKind::StateChanged {
                    from: Some("open".into()),
                    to: Some("in_progress".into())
                },
                &ChangeKind::PointsChanged {
                    from: Some(100.into()),
                    to: Some(250.into())
                },
            ]
        );
        assert_eq!(
            serde_json::to_value(&changed.changes[0])?["type"],
            "applications_changed"
        );

        let failure_time = expiry + TimeDelta::seconds(1);
        let failure =
            Watcher::new(&mut store, &source, failure_time, TTL, Freshness::Fresh).check(None)?;
        assert!(failure.partial);
        assert!(failure.changes.is_empty());
        assert_eq!(store.watch_log(Some(ID), None)?.len(), 2);

        let gone_time = failure_time + TimeDelta::seconds(1);
        let gone =
            Watcher::new(&mut store, &source, gone_time, TTL, Freshness::Fresh).check(None)?;
        assert_eq!(gone.changes.len(), 1);
        assert_eq!(gone.changes[0].kind, ChangeKind::Disappeared);
        let still_gone = Watcher::new(
            &mut store,
            &source,
            gone_time + TimeDelta::seconds(1),
            TTL,
            Freshness::Default,
        )
        .check(None)?;
        assert!(still_gone.changes.is_empty());
        assert!(source.0.borrow().is_empty());

        assert!(store.watch_remove(ID)?);
        assert!(store.watchlist()?.is_empty());
        let log = store.watch_log(Some(ID), Some(expiry))?;
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].changes, gone.changes);
        assert_eq!(log[1].changes, changed.changes);
        Ok(())
    }

    #[test]
    fn offline_watch_distinguishes_missing_cache_from_stale_data() -> Result<()> {
        let mut store = Store::memory()?;
        let source = Fixture(RefCell::new(VecDeque::new()));
        let time = now();
        store.watch_add(ID, None, time)?;
        let empty = Watcher::new(&mut store, &source, time, TTL, Freshness::Offline).check(None)?;
        assert!(empty.partial);
        assert!(empty.warnings[0].contains("no cache"));
        assert!(store.watch_log(None, None)?.is_empty());

        store.upsert_issue(&json!({"id": ID, "state": "open"}), time)?;
        let later = time + TimeDelta::hours(1);
        let stale =
            Watcher::new(&mut store, &source, later, TTL, Freshness::Offline).check(None)?;
        assert!(!stale.partial);
        assert_eq!(stale.as_of, Some(time));
        assert!(stale.warnings[0].contains("stale Wave cache"));
        assert!(store.watch_log(None, None)?[0].snapshot.present);
        Ok(())
    }

    #[test]
    fn cached_checks_report_newer_issue_data_once_without_extending_the_watch_ttl() -> Result<()> {
        for freshness in [Freshness::Offline, Freshness::Default] {
            let mut store = Store::memory()?;
            let closed = json!({"id": ID, "state": "closed"});
            let source = Fixture(RefCell::new(VecDeque::from([
                Ok(Some(json!({"id": ID, "state": "open"}))),
                Ok(Some(closed.clone())),
            ])));
            let start = now();
            store.watch_add(ID, None, start)?;
            Watcher::new(&mut store, &source, start, TTL, Freshness::Default).check(None)?;

            let updated = start + TimeDelta::seconds(299);
            store.upsert_issue(&closed, updated)?;
            let changed = Watcher::new(&mut store, &source, updated, TTL, freshness).check(None)?;
            assert_eq!(changed.as_of, Some(updated));
            assert!(!changed.partial);
            assert!(matches!(
                changed.changes.as_slice(),
                [ChangeEvent {
                    kind: ChangeKind::StateChanged { .. },
                    ..
                }]
            ));

            let expiry = start + TimeDelta::seconds(300);
            let offline =
                Watcher::new(&mut store, &source, expiry, TTL, Freshness::Offline).check(None)?;
            assert!(offline.warnings.is_empty());
            assert!(offline.changes.is_empty());
            assert_eq!(offline.as_of, Some(updated));
            assert_eq!(source.0.borrow().len(), 1);
            assert_eq!(store.watch_log(None, None)?.len(), 2);

            let refreshed =
                Watcher::new(&mut store, &source, expiry, TTL, Freshness::Default).check(None)?;
            assert_eq!(refreshed.as_of, Some(expiry));
            assert!(refreshed.changes.is_empty());
            assert!(source.0.borrow().is_empty());
        }
        Ok(())
    }

    #[test]
    fn cached_checks_follow_newer_missing_and_reappearing_issues() -> Result<()> {
        let mut store = Store::memory()?;
        let issue = json!({"id": ID, "state": "open"});
        let source = Fixture(RefCell::new(VecDeque::from([
            Ok(Some(issue.clone())),
            Ok(None),
        ])));
        let start = now();
        store.watch_add(ID, None, start)?;
        Watcher::new(&mut store, &source, start, TTL, Freshness::Default).check(None)?;

        let missing = start + TimeDelta::seconds(1);
        store.set_issue_missing(ID, missing)?;
        let gone =
            Watcher::new(&mut store, &source, missing, TTL, Freshness::Default).check(None)?;
        assert_eq!(gone.as_of, Some(missing));
        assert_eq!(gone.changes[0].kind, ChangeKind::Disappeared);

        let fresh = start + TimeDelta::seconds(2);
        let absent = Watcher::new(&mut store, &source, fresh, TTL, Freshness::Fresh).check(None)?;
        assert!(absent.changes.is_empty());
        let back = start + TimeDelta::seconds(3);
        store.upsert_issue(&issue, back)?;
        let reappeared =
            Watcher::new(&mut store, &source, back, TTL, Freshness::Offline).check(None)?;
        assert_eq!(reappeared.as_of, Some(back));
        assert_eq!(reappeared.changes[0].kind, ChangeKind::Reappeared);
        Ok(())
    }

    #[test]
    fn listing_refresh_does_not_delay_watched_issue_detail_refresh() -> Result<()> {
        let mut store = Store::memory()?;
        let source = Fixture(RefCell::new(VecDeque::from([
            Ok(Some(json!({"id": ID, "pendingApplicationsCount": 0}))),
            Ok(Some(json!({"id": ID, "pendingApplicationsCount": 1}))),
        ])));
        let start = now();
        store.watch_add(ID, None, start)?;
        let baseline =
            Watcher::new(&mut store, &source, start, TTL, Freshness::Default).check(None)?;
        assert!(baseline.changes.is_empty());

        store.upsert_issue(
            &json!({"id": ID, "pendingApplicationsCount": 0}),
            start + TimeDelta::seconds(299),
        )?;
        let expiry = start + TimeDelta::seconds(301);
        let check =
            Watcher::new(&mut store, &source, expiry, TTL, Freshness::Default).check(None)?;
        assert!(matches!(
            check.changes.as_slice(),
            [ChangeEvent {
                kind: ChangeKind::ApplicationsChanged {
                    from: Some(0),
                    to: Some(1)
                },
                ..
            }]
        ));
        assert_eq!(check.as_of, Some(expiry));
        assert!(source.0.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn snapshots_keep_github_baseline_across_wave_only_runs() -> Result<()> {
        let mut store = Store::memory()?;
        let time = now();
        store.watch_add(ID, None, time)?;
        let wave = json!({"id": ID, "state": "open", "assignees": ["beta", "alpha"]});
        let mut baseline = Snapshot::from_issue(Some(&wave), time);
        let github = GhIssueStatus::new("o/r", "open", [], []);
        baseline.github = Some(github.clone());
        baseline.github_as_of = Some(time);
        assert!(store.record_watch_snapshot(ID, time, baseline)?.is_empty());

        let later = time + TimeDelta::minutes(10);
        let reordered = json!({"id": ID, "state": "open", "assignees": ["alpha", "beta"]});
        let next = Snapshot::from_issue(Some(&reordered), later);
        assert!(store.record_watch_snapshot(ID, later, next)?.is_empty());
        assert_eq!(
            store.watch_log(None, None)?[0].snapshot.github.as_ref(),
            Some(&github)
        );

        let last = later + TimeDelta::minutes(10);
        let mut snapshot = Snapshot::from_issue(Some(&reordered), last);
        let pull = GhPr::new("https://github.com/o/r/pull/2", "open", false, Some(true));
        let github = GhIssueStatus::new("o/r", "open", [], [pull]);
        assert_eq!(github.linked_prs, ["https://github.com/o/r/pull/2"]);
        snapshot.github = Some(github.clone());
        snapshot.github_as_of = Some(last);
        let changes = store.record_watch_snapshot(ID, last, snapshot)?;
        assert!(
            matches!(&changes[..], [ChangeEvent { kind: ChangeKind::GitHubChanged { to, .. }, .. }] if to == &github)
        );
        assert_eq!(serde_json::to_value(&changes[0])?["type"], "github_changed");
        Ok(())
    }

    #[test]
    fn snapshots_from_before_pull_request_states_do_not_look_changed() -> Result<()> {
        let mut store = Store::memory()?;
        let time = now();
        store.watch_add(ID, None, time)?;
        // A snapshot as 0.3.1 stored it: the GitHub status has no `prs`.
        let url = "https://github.com/o/r/pull/2";
        let old = json!({
            "present": true, "wave_as_of": time, "pending_applications_count": 1,
            "assigned_applicant": null, "assignees": [], "pr_link": null,
            "state": "open", "points": 100,
            "github": {"state": "open", "assignees": [], "linked_prs": [url]},
            "github_as_of": time,
        });
        store.conn.execute(
            "INSERT INTO snapshots(issue_id,taken_at,data) VALUES(?1,?2,?3)",
            params![ID, db_time(time), old.to_string()],
        )?;

        let wave = json!({"id": ID, "state": "open", "pendingApplicationsCount": 1, "points": 100});
        let observe = |at: DateTime<Utc>, pull_state: &str| {
            let mut snapshot = Snapshot::from_issue(Some(&wave), at);
            let pull = GhPr::new(url, pull_state, false, Some(true));
            snapshot.github = Some(GhIssueStatus::new("o/r", "open", [], [pull]));
            snapshot.github_as_of = Some(at);
            snapshot
        };
        // The same pull request, now with its state: nothing changed.
        let upgraded = time + TimeDelta::minutes(40);
        assert!(store
            .record_watch_snapshot(ID, upgraded, observe(upgraded, "open"))?
            .is_empty());
        let log = store.watch_log(Some(ID), None)?;
        assert_eq!(log.len(), 2);
        assert!(log.iter().all(|entry| entry.changes.is_empty()));
        assert_eq!(log[1].snapshot.github.as_ref().unwrap().prs, None);
        assert_eq!(log[1].snapshot.github.as_ref().unwrap().linked_prs, [url]);

        // A later merge is a real change.
        let merged = upgraded + TimeDelta::minutes(40);
        let changes = store.record_watch_snapshot(ID, merged, observe(merged, "merged"))?;
        let [ChangeEvent {
            kind: ChangeKind::GitHubChanged { from, to },
            ..
        }] = &changes[..]
        else {
            panic!("{changes:?}");
        };
        assert_eq!(from.prs.as_ref().unwrap()[0].state, "open");
        assert_eq!(to.prs.as_ref().unwrap()[0].state, "merged");
        assert_eq!(to.available, Some(true));
        Ok(())
    }

    #[test]
    fn watch_check_reads_every_github_status_through_the_cached_batch() -> Result<()> {
        const OTHER: &str = "22fd5c8a-7fbe-4875-988e-6486ac9d7848";
        const UNCHECKED: &str = "32fd5c8a-7fbe-4875-988e-6486ac9d7848";
        let mut store = Store::memory()?;
        let source = Fixture(RefCell::new(VecDeque::new()));
        let time = now();
        for (id, number) in [(ID, 1), (OTHER, 2), (UNCHECKED, 3)] {
            store.watch_add(id, None, time)?;
            store.upsert_issue(
                &json!({
                    "id": id, "state": "open", "gitHubIssueNumber": number,
                    "repo": {"gitHubRepoFullName": "o/r"},
                }),
                time,
            )?;
        }
        let pull = GhPr::new("https://github.com/o/r/pull/9", "open", false, Some(true));
        let taken = GhIssueStatus::new("o/r", "open", [], [pull]);
        cache_status(
            &store,
            "o/r",
            1,
            Some(&GhIssueStatus::new("o/r", "open", [], [])),
            time,
        )?;
        cache_status(&store, "o/r", 2, Some(&taken), time)?;

        let gateway = Arc::new(Gateway::new(1, HostPolicy::default())?);
        let github =
            GitHubClient::with_token(Arc::clone(&gateway), Duration::from_secs(1800), None);
        let check = Watcher::new(&mut store, &source, time, TTL, Freshness::Offline)
            .check(Some(&github))?;
        assert_eq!(gateway.metrics().requests, 0);
        assert!(check.partial && check.changes.is_empty());
        assert_eq!(
            check.warnings,
            ["no cached GitHub response in offline mode"]
        );
        let status = |id: &str| -> Result<Option<GhIssueStatus>> {
            Ok(store.watch_log(Some(id), None)?[0].snapshot.github.clone())
        };
        assert_eq!(status(ID)?.unwrap().available, Some(true));
        assert_eq!(status(OTHER)?, Some(taken));
        assert_eq!(status(UNCHECKED)?, None);
        Ok(())
    }

    #[test]
    fn confirmed_facts_are_recorded_while_the_verdict_stays_unknown() -> Result<()> {
        let mut store = Store::memory()?;
        let source = Fixture(RefCell::new(VecDeque::new()));
        let start = now();
        store.watch_add(ID, None, start)?;
        store.upsert_issue(
            &json!({
                "id": ID, "state": "open", "gitHubIssueNumber": 1,
                "repo": {"gitHubRepoFullName": "o/r"},
            }),
            start,
        )?;
        // A busy issue: one check reads only its latest link events.
        let busy = |assignees: &[&str], prs: Vec<GhPr>| GhIssueStatus {
            truncated: true,
            ..GhIssueStatus::new(
                "o/r",
                "open",
                assignees.iter().map(|login| (*login).to_owned()),
                prs,
            )
        };
        let gateway = Arc::new(Gateway::new(1, HostPolicy::default())?);
        let github =
            GitHubClient::with_token(Arc::clone(&gateway), Duration::from_secs(1800), None);
        let mut check = |minute: i64, status: &GhIssueStatus| -> Result<WatchCheck> {
            let time = start + chrono::TimeDelta::minutes(minute);
            cache_status(&store, "o/r", 1, Some(status), time)?;
            Watcher::new(&mut store, &source, time, TTL, Freshness::Offline).check(Some(&github))
        };
        const DOUBT: &str = "GitHub issue o/r#1 has more linked activity than one check reads (100 events); an older pull request may still mention it";

        // Assigned, so taken whatever the older events hold.
        let baseline = check(0, &busy(&["alice"], vec![]))?;
        assert!(!baseline.partial && baseline.changes.is_empty());

        // The assignee leaves. GitHub confirms that nobody is assigned,
        // though not that the issue is free: the fact is recorded and
        // reported, and the verdict stays open.
        let left = check(1, &busy(&[], vec![]))?;
        assert!(left.partial);
        assert_eq!(left.warnings, [DOUBT]);
        let [ChangeEvent {
            kind: ChangeKind::GitHubChanged { from, to },
            ..
        }] = &left.changes[..]
        else {
            panic!("{:?}", left.changes);
        };
        assert_eq!(from.assignees, ["alice"]);
        assert_eq!(from.available, Some(false));
        assert!(to.assignees.is_empty() && to.truncated);
        assert_eq!((to.available, to.taken_by), (None, None));

        // Nothing changed since: no event, and still no verdict.
        let same = check(2, &busy(&[], vec![]))?;
        assert!(same.partial && same.changes.is_empty());

        // An open pull request of the repository mentions the issue: new
        // activity that takes it. Then the mention leaves the window of
        // events that are read, which is no change: it may still be open.
        let mention = GhPr::new("https://github.com/o/r/pull/9", "open", false, Some(false));
        let mentioned = check(3, &busy(&[], vec![mention]))?;
        assert!(!mentioned.partial);
        let [ChangeEvent {
            kind: ChangeKind::GitHubChanged { from, to },
            ..
        }] = &mentioned.changes[..]
        else {
            panic!("{:?}", mentioned.changes);
        };
        assert_eq!((from.available, to.available), (None, Some(false)));
        let slid = check(4, &busy(&[], vec![]))?;
        assert!(slid.partial && slid.changes.is_empty());
        assert_eq!(gateway.metrics().requests, 0);

        // A check that fails keeps the last confirmed facts.
        let time = start + chrono::TimeDelta::hours(2);
        let gateway = Arc::new(Gateway::new(1, HostPolicy::default())?);
        let github = GitHubClient::with_token(gateway, Duration::from_secs(60), None);
        let failed = Watcher::new(&mut store, &source, time, TTL, Freshness::Offline)
            .check(Some(&github))?;
        assert!(failed.changes.is_empty());
        let log = store.watch_log(Some(ID), None)?;
        assert_eq!(
            log[0].snapshot.github.as_ref().unwrap().assignees,
            Vec::<String>::new()
        );
        Ok(())
    }
}
