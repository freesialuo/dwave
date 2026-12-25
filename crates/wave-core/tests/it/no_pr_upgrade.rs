//! `--no-pr` listings cached before dwave recorded Wave's own PR
//! classification. Wave can put an issue in its `hasPr=true` set while the
//! record has `prLink: null`, so such a listing may hold extra candidates
//! that only a full sync removes. The source answers by predicate, never by
//! request order.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;
use wave_core::engine::{Engine, EngineConfig, Freshness, Listing, ListingOptions};
use wave_core::filter::{Filter, NextSync};
use wave_core::repos::available_filter;
use wave_core::source::{Page, RemoteQuery, RepoQuery, WaveSource};
use wave_core::store::Store;

const OLD: &str = "2026-11-01T00:00:00Z";

/// `open` issues without a PR, then two that Wave counts as having one
/// although their records do not show it.
struct Wave {
    open: usize,
    requests: RefCell<Vec<RemoteQuery>>,
}

impl Wave {
    fn new(open: usize) -> Self {
        Self {
            open,
            requests: RefCell::default(),
        }
    }

    fn take(&self) -> Vec<RemoteQuery> {
        self.requests.take()
    }

    fn row(id: String, updated: &str) -> Value {
        json!({
            "id": id, "waveProgramId": "program", "title": "Issue", "state": "open",
            "points": 100, "pendingApplicationsCount": 0, "assignedApplicant": null,
            "prLink": null, "updatedAt": updated, "createdAt": OLD,
            "repo": {"id": "repo", "gitHubRepoFullName": "owner/repo"},
        })
    }
}

impl WaveSource for Wave {
    fn program(&self, _: &str) -> Result<Value> {
        Ok(json!({"id": "program"}))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
        bail!("no waves endpoint")
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Value>> {
        self.requests.borrow_mut().push(query.clone());
        // One recent row keeps the incremental window off the old ones.
        let mut rows = Vec::new();
        if query.has_pr != Some(true) {
            rows.push(Self::row("recent".into(), "2026-12-01T00:00:00Z"));
            rows.extend((1..self.open).map(|n| Self::row(format!("open-{n}"), OLD)));
        }
        if query.has_pr != Some(false) {
            rows.extend((1..=2).map(|n| Self::row(format!("hidden-{n}"), OLD)));
        }
        let start = cursor.map_or(0, |cursor| cursor.parse().unwrap());
        let end = (start + query.limit as usize).min(rows.len());
        Ok(Page {
            total: Some(rows.len() as u64),
            next_cursor: (end < rows.len()).then(|| end.to_string()),
            data: rows[start..end].to_vec(),
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Value>> {
        bail!("no issue endpoint")
    }

    fn program_repos(&self, _: &str, _: &RepoQuery) -> Result<Page<Value>> {
        bail!("no repository endpoint")
    }
}

fn config(max_requests: u64) -> EngineConfig {
    EngineConfig {
        max_requests,
        listing_ttl: Duration::from_secs(3600),
        ..EngineConfig::default()
    }
}

fn whole(freshness: Freshness) -> ListingOptions {
    ListingOptions {
        freshness,
        all: true,
        ..ListingOptions::default()
    }
}

fn list(
    store: &mut Store,
    wave: &Wave,
    budget: u64,
    filter: &Filter,
    options: ListingOptions,
) -> Result<Listing> {
    Engine::new(store, wave, config(budget)).list("stellar", filter, options)
}

fn ids(listing: &Listing) -> Vec<&str> {
    let mut ids: Vec<_> = listing
        .data
        .iter()
        .map(|issue| issue["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

fn unconfirmed(warnings: &[String]) -> bool {
    warnings
        .iter()
        .any(|warning| warning.contains("cannot confirm Wave's no-PR filter"))
}

struct Database(PathBuf);

impl Drop for Database {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

/// A store whose synced `--unassigned --no-pr` scope looks as 0.8.2 left it:
/// the hidden rows are members and nothing says the filter was verified.
fn legacy(name: &str, wave: &Wave) -> Result<(Store, Database)> {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("no-pr-{name}-{}.db", std::process::id()));
    let database = Database(path.clone());
    let mut store = Store::open(&path)?;
    list(
        &mut store,
        wave,
        50,
        &available_filter(),
        whole(Freshness::Default),
    )?;
    // Another scope brings the hidden rows into the issue table.
    list(
        &mut store,
        wave,
        50,
        &Filter::default(),
        whole(Freshness::Default),
    )?;
    let conn = rusqlite::Connection::open(&path)?;
    let scope: String = conn.query_row(
        "SELECT scope FROM sync_state WHERE json_extract(state_json, '$.no_pr_verified')",
        [],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE sync_state SET state_json = json_remove(state_json, '$.no_pr_verified') WHERE scope = ?1",
        [&scope],
    )?;
    conn.execute(
        "INSERT INTO scope_membership(scope, generation, issue_id, position, last_seen)
         SELECT ?1, (SELECT json_extract(state_json, '$.generation') FROM sync_state WHERE scope = ?1),
                id, 1000, 0 FROM issues WHERE id LIKE 'hidden-%'",
        [&scope],
    )?;
    wave.take();
    Ok((store, database))
}

#[test]
fn the_first_online_sync_verifies_a_legacy_no_pr_listing() -> Result<()> {
    let wave = Wave::new(3);
    let (mut store, _database) = legacy("verify", &wave)?;
    let filter = available_filter();

    let offline = list(&mut store, &wave, 50, &filter, whole(Freshness::Offline))?;
    assert_eq!(offline.data.len(), 5);
    assert!(offline.partial && unconfirmed(&offline.warnings));
    assert!(wave.take().is_empty());

    let verified = list(&mut store, &wave, 50, &filter, whole(Freshness::Fresh))?;
    assert!(!verified.partial, "{:?}", verified.warnings);
    let mut clean = Store::memory()?;
    let clean = list(&mut clean, &wave, 50, &filter, whole(Freshness::Default))?;
    assert_eq!(ids(&verified), ids(&clean));

    // Verified once, it is read and refreshed like any other listing.
    wave.take();
    let offline = list(&mut store, &wave, 50, &filter, whole(Freshness::Offline))?;
    assert_eq!(ids(&offline), ids(&clean));
    assert!(!offline.partial && wave.take().is_empty());
    let refreshed = list(&mut store, &wave, 50, &filter, whole(Freshness::Fresh))?;
    assert_eq!(ids(&refreshed), ids(&clean));
    let partitions: Vec<_> = wave.take().iter().map(|query| query.has_pr).collect();
    assert_eq!(partitions, [Some(true), Some(false)], "incremental again");
    Ok(())
}

#[test]
fn an_interrupted_legacy_refresh_makes_way_for_the_verification() -> Result<()> {
    let wave = Wave::new(3);
    let (mut store, database) = legacy("interrupted", &wave)?;
    // An incremental scan paused on a cursor over both PR partitions.
    let changed = rusqlite::Connection::open(&database.0)?.execute(
        "UPDATE sync_state SET state_json = json_set(state_json, '$.run', json(?1))
         WHERE json_extract(scope, '$[1].has_pr') IS NOT NULL",
        [json!({
            "kind": "Incremental", "generation": 1, "cursor": "1", "position": 1,
            "fetched_at": null, "high_water": null,
        })
        .to_string()],
    )?;
    assert_eq!(changed, 1);
    let filter = available_filter();
    let listing = list(&mut store, &wave, 50, &filter, whole(Freshness::Default))?;
    assert!(!listing.partial, "{:?}", listing.warnings);
    assert_eq!(ids(&listing), ["open-1", "open-2", "recent"]);
    Ok(())
}

#[test]
fn a_verification_over_budget_refreshes_and_stays_partial() -> Result<()> {
    let wave = Wave::new(501);
    let (mut store, _database) = legacy("budget", &wave)?;
    let filter = available_filter();

    // Six pages do not fit; the incremental refresh does.
    let tight = list(&mut store, &wave, 5, &filter, whole(Freshness::Fresh))?;
    assert!(tight.partial && unconfirmed(&tight.warnings));
    assert_eq!(tight.data.len(), 503);
    assert!(wave.take().len() <= 4);

    let verified = list(&mut store, &wave, 50, &filter, whole(Freshness::Fresh))?;
    assert!(!verified.partial, "{:?}", verified.warnings);
    assert_eq!(verified.data.len(), 501);
    Ok(())
}

#[test]
fn verification_leaves_other_scopes_and_discovery_baselines_alone() -> Result<()> {
    let wave = Wave::new(3);
    let (mut store, _database) = legacy("scopes", &wave)?;
    let discover = |freshness| ListingOptions {
        new_since_last: true,
        freshness,
        ..ListingOptions::default()
    };
    let all = Filter::default();
    list(&mut store, &wave, 50, &all, discover(Freshness::Default))?;
    wave.take();

    list(
        &mut store,
        &wave,
        50,
        &available_filter(),
        whole(Freshness::Fresh),
    )?;
    wave.take();
    let other = list(&mut store, &wave, 50, &all, discover(Freshness::Default))?;
    assert!(other.data.is_empty() && !other.partial);
    assert!(wave.take().is_empty(), "the other scope is still fresh");
    let other = list(&mut store, &wave, 50, &all, whole(Freshness::Offline))?;
    assert_eq!(other.data.len(), 5);
    Ok(())
}

#[test]
fn explain_says_what_the_verification_costs() -> Result<()> {
    let wave = Wave::new(501);
    let (mut store, _database) = legacy("explain", &wave)?;
    let filter = available_filter();
    let fresh = whole(Freshness::Fresh);
    let (plan, warnings) =
        Engine::new(&mut store, &wave, config(50)).explain_measured("stellar", &filter, fresh)?;
    assert_eq!(plan.next_sync, Some(NextSync::Full));
    let run = plan.next_run.unwrap();
    assert!(
        warnings.iter().any(|warning| warning.contains("verifies")),
        "{warnings:?}"
    );
    wave.take();
    let listing = list(&mut store, &wave, 50, &filter, fresh)?;
    assert!(!listing.partial);
    assert_eq!(run.probe + run.pages.unwrap(), wave.take().len() as u64);

    let (mut store, _database) = legacy("explain-tight", &wave)?;
    let (plan, warnings) =
        Engine::new(&mut store, &wave, config(5)).explain_measured("stellar", &filter, fresh)?;
    assert_eq!(plan.next_sync, Some(NextSync::Incremental));
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("does not fit")),
        "{warnings:?}"
    );
    Ok(())
}
