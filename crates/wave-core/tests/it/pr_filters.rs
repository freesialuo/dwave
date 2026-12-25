//! `--has-pr` and `--no-pr` against Wave's own PR classification, which can
//! count an issue as having a PR while its record has `prLink: null`. The
//! source answers by predicate, never by request order.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use wave_core::engine::{Engine, EngineConfig, Freshness, Listing, ListingOptions};
use wave_core::filter::{Filter, NextSync, WAVE_HAS_PR_FIELD};
use wave_core::source::{Page, RemoteQuery, RepoQuery, WaveSource};
use wave_core::store::Store;

/// Rows with Wave's own classification, newest first.
struct Wave {
    rows: RefCell<Vec<(Value, bool)>>,
    requests: RefCell<Vec<RemoteQuery>>,
}

fn row(id: &str, link: bool) -> Value {
    json!({
        "id": id, "waveProgramId": "program", "title": "Issue", "state": "open",
        "points": 100, "pendingApplicationsCount": 0, "assignedApplicant": null,
        "prLink": link.then_some("https://github.com/owner/repo/pull/2"),
        "updatedAt": "2026-12-01T00:00:00Z", "createdAt": "2026-11-01T00:00:00Z",
        "repo": {"id": "repo", "gitHubRepoFullName": "owner/repo"},
    })
}

impl Wave {
    /// `merged` has a historical merged PR on GitHub, which Wave does not
    /// count and its record does not show.
    fn new() -> Self {
        Self {
            rows: RefCell::new(vec![
                (row("hidden-1", false), true),
                (row("linked", true), true),
                (row("merged", false), false),
                (row("hidden-2", false), true),
                (row("plain", false), false),
            ]),
            requests: RefCell::default(),
        }
    }

    fn classify(&self, id: &str, has_pr: bool) {
        for (row, class) in self.rows.borrow_mut().iter_mut() {
            if row["id"] == id {
                *class = has_pr;
            }
        }
    }

    fn partitions(&self) -> Vec<Option<bool>> {
        let requests = self.requests.take();
        requests.iter().map(|query| query.has_pr).collect()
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
        let rows: Vec<Value> = self
            .rows
            .borrow()
            .iter()
            .filter(|(_, class)| query.has_pr.is_none_or(|wanted| wanted == *class))
            .map(|(row, _)| row.clone())
            .collect();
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

fn pr(has_pr: bool) -> Filter {
    Filter {
        has_pr: Some(has_pr),
        ..Filter::default()
    }
}

fn whole(freshness: Freshness) -> ListingOptions {
    ListingOptions {
        freshness,
        all: true,
        ..ListingOptions::default()
    }
}

fn list(store: &mut Store, wave: &Wave, has_pr: bool, options: ListingOptions) -> Result<Listing> {
    Engine::new(store, wave, EngineConfig::default()).list("stellar", &pr(has_pr), options)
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

#[test]
fn full_and_paged_listings_follow_waves_classification() -> Result<()> {
    let wave = Wave::new();
    for (has_pr, expected) in [
        (true, vec!["hidden-1", "hidden-2", "linked"]),
        (false, vec!["merged", "plain"]),
    ] {
        let full = list(
            &mut Store::memory()?,
            &wave,
            has_pr,
            whole(Freshness::Default),
        )?;
        assert_eq!(ids(&full), expected);
        assert_eq!(full.total, expected.len() as u64);
        assert!(!full.partial && full.total_exact, "{:?}", full.warnings);

        let mut store = Store::memory()?;
        let mut paged = Vec::new();
        for page in 1..=expected.len() as u32 {
            let options = ListingOptions {
                limit: 1,
                page,
                ..ListingOptions::default()
            };
            let listing = list(&mut store, &wave, has_pr, options)?;
            paged.extend(ids(&listing).into_iter().map(str::to_owned));
        }
        paged.sort_unstable();
        assert_eq!(paged, expected);
    }
    Ok(())
}

#[test]
fn a_row_without_a_link_is_marked_and_never_given_one() -> Result<()> {
    let wave = Wave::new();
    let listing = list(
        &mut Store::memory()?,
        &wave,
        true,
        whole(Freshness::Default),
    )?;
    for issue in &listing.data {
        let hidden = issue["id"] != "linked";
        assert_eq!(issue["prLink"].is_null(), hidden, "{issue}");
        assert_eq!(issue.get(WAVE_HAS_PR_FIELD).is_some(), hidden, "{issue}");
    }
    assert!(listing
        .warnings
        .iter()
        .any(|warning| warning.starts_with("2 listed issue(s) show no PR link")));
    Ok(())
}

#[test]
fn an_incremental_refresh_keeps_hidden_prs_and_follows_reclassification() -> Result<()> {
    let wave = Wave::new();
    let mut store = Store::memory()?;
    list(&mut store, &wave, true, whole(Freshness::Default))?;
    list(&mut store, &wave, false, whole(Freshness::Default))?;
    wave.classify("hidden-1", false);
    wave.classify("plain", true);
    wave.partitions();

    let present = list(&mut store, &wave, true, whole(Freshness::Fresh))?;
    assert_eq!(ids(&present), ["hidden-2", "linked", "plain"]);
    assert!(!present.partial, "{:?}", present.warnings);
    assert_eq!(wave.partitions(), [Some(false), Some(true)]);
    let absent = list(&mut store, &wave, false, whole(Freshness::Fresh))?;
    assert_eq!(ids(&absent), ["hidden-1", "merged"]);
    assert_eq!(wave.partitions(), [Some(true), Some(false)]);

    let offline = list(&mut store, &wave, true, whole(Freshness::Offline))?;
    assert_eq!(ids(&offline), ids(&present));
    assert!(!offline.partial);
    Ok(())
}

#[test]
fn a_listing_without_the_classification_says_it_may_omit_issues() -> Result<()> {
    let wave = Wave::new();
    let mut store = Store::memory()?;
    Engine::new(&mut store, &wave, EngineConfig::default()).list(
        "stellar",
        &Filter::default(),
        whole(Freshness::Default),
    )?;
    let offline = list(&mut store, &wave, true, whole(Freshness::Offline))?;
    assert_eq!(ids(&offline), ["linked"]);
    assert!(offline.partial && !offline.total_exact);
    assert!(offline
        .warnings
        .iter()
        .any(|warning| warning.contains("has-PR filter and may omit issues")));
    Ok(())
}

#[test]
fn explain_forecasts_both_partitions_of_a_has_pr_refresh() -> Result<()> {
    let wave = Wave::new();
    let mut store = Store::memory()?;
    list(&mut store, &wave, true, whole(Freshness::Default))?;
    let plan = Engine::new(&mut store, &wave, EngineConfig::default()).explain(
        "stellar",
        &pr(true),
        whole(Freshness::Fresh),
    )?;
    assert_eq!(plan.next_sync, Some(NextSync::Incremental));
    assert_eq!(plan.next_run.unwrap().pages, Some(2));
    Ok(())
}
