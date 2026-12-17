//! `Engine::issues_by_github`: the Wave records of GitHub issues, batched
//! per repository, against a made-up Wave source. No test reaches the
//! network.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use wave_core::engine::{Engine, EngineConfig, Freshness, WaveLookup};
use wave_core::source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource};
use wave_core::store::Store;

const PROGRAM: &str = "program-id";

/// Repository `org/alpha` (UUID `alpha-id`) holds Wave issues #1 and #2,
/// one per page; `org/beta` (`beta-id`) holds #7. `elsewhere/repo` is not
/// in the program. Every request is recorded.
#[derive(Default)]
struct Source {
    requests: RefCell<Vec<String>>,
    /// Wave issues missing from the listing, as if removed from Wave.
    removed: Vec<u64>,
}

fn wave_issue(repo: &str, repo_id: &str, number: u64) -> Value {
    json!({
        "id": format!("wave-{number}"), "state": "open", "title": format!("Issue {number}"),
        "waveProgramId": PROGRAM, "updatedAt": "2026-12-01T00:00:00Z", "points": 10 * number,
        "gitHubIssueNumber": number,
        "repo": { "id": repo_id, "gitHubRepoFullName": repo },
    })
}

impl Source {
    fn requests(&self) -> Vec<String> {
        self.requests.borrow().clone()
    }

    fn count(&self) -> usize {
        self.requests.borrow().len()
    }
}

impl WaveSource for Source {
    fn program(&self, slug: &str) -> Result<Program> {
        self.requests.borrow_mut().push(format!("program {slug}"));
        Ok(json!({ "id": PROGRAM, "slug": slug }))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Wave>> {
        bail!("no waves")
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Issue>> {
        let repo_id = query.repo_id.clone().expect("listings are per repository");
        assert_eq!(query.state, None, "every state is listed");
        self.requests
            .borrow_mut()
            .push(format!("issues {repo_id} {cursor:?}"));
        let keep = |issue: &Value| {
            !self
                .removed
                .contains(&issue["gitHubIssueNumber"].as_u64().unwrap())
        };
        let (data, next_cursor) = match (repo_id.as_str(), cursor) {
            ("alpha-id", None) => (vec![wave_issue("org/alpha", "alpha-id", 1)], Some("2")),
            ("alpha-id", Some("2")) => (vec![wave_issue("org/alpha", "alpha-id", 2)], None),
            ("beta-id", None) => (vec![wave_issue("org/beta", "beta-id", 7)], None),
            other => panic!("unexpected listing {other:?}"),
        };
        Ok(Page {
            data: data.into_iter().filter(keep).collect(),
            total: None,
            next_cursor: next_cursor.map(str::to_owned),
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Issue>> {
        bail!("issues are looked up by repository")
    }

    fn program_repos(&self, program_id: &str, query: &RepoQuery) -> Result<Page<Value>> {
        assert_eq!(program_id, PROGRAM);
        let search = query.search.clone().unwrap_or_default();
        self.requests.borrow_mut().push(format!("repos {search}"));
        // Wave's fuzzy search also returns near matches.
        let data = [("org/alpha", "alpha-id"), ("org/beta", "beta-id")]
            .into_iter()
            .filter(|(name, _)| name.starts_with(search.split('/').next().unwrap()))
            .map(|(name, id)| json!({ "id": format!("record-{id}"), "repo": { "id": id, "gitHubRepoFullName": name } }))
            .collect();
        Ok(Page {
            data,
            total: None,
            next_cursor: None,
        })
    }
}

fn references(list: &[(&str, u64)]) -> Vec<(String, u64)> {
    list.iter()
        .map(|(repo, number)| ((*repo).to_owned(), *number))
        .collect()
}

fn config(max_requests: u64) -> EngineConfig {
    EngineConfig {
        max_requests,
        ..EngineConfig::default()
    }
}

fn kinds(lookup: &wave_core::engine::GitHubLookup) -> Vec<WaveLookup> {
    lookup.results.iter().map(|(how, _)| *how).collect()
}

#[test]
fn issues_are_found_per_repository_cached_and_absences_are_definite() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Source::default();
    let wanted = references(&[
        ("org/alpha", 2),
        ("elsewhere/repo", 3),
        ("org/alpha", 1),
        ("org/alpha", 99),
        ("ORG/beta", 7),
    ]);
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    use WaveLookup::*;
    assert_eq!(
        kinds(&lookup),
        [Fetched, NotInWave, Fetched, NotInWave, Fetched]
    );
    assert!(lookup.warnings.is_empty(), "{:?}", lookup.warnings);
    assert_eq!(lookup.results[0].1.as_ref().unwrap()["id"], "wave-2");
    assert_eq!(lookup.results[4].1.as_ref().unwrap()["points"], 70);
    // One program read, one repository search and the listing per
    // repository: org/alpha's two pages serve #1, #2 and the absent #99.
    assert_eq!(
        source.requests(),
        [
            "program stellar",
            "repos org/alpha",
            "issues alpha-id None",
            "issues alpha-id Some(\"2\")",
            "repos elsewhere/repo",
            // The first search also listed org/beta, so its UUID is known.
            "issues beta-id None",
        ]
    );

    // The next run, and an offline one, answer from the cache.
    for freshness in [Freshness::Default, Freshness::Offline] {
        let again = Engine::new(&mut store, &source, config(50))
            .issues_by_github("stellar", &wanted, freshness)?;
        assert_eq!(
            kinds(&again),
            [Cached, NotInWave, Cached, NotInWave, Cached]
        );
        assert_eq!(again.results[0].1, lookup.results[0].1);
    }
    assert_eq!(source.count(), 6);
    assert!(store.cached_issue_by_github("org/alpha", 1)?.is_some());
    Ok(())
}

#[test]
fn offline_and_a_spent_budget_say_why_an_issue_was_not_looked_up() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Source::default();
    let wanted = references(&[("org/alpha", 1), ("org/beta", 7)]);
    let offline = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Offline,
    )?;
    assert_eq!(kinds(&offline), [WaveLookup::SkippedOffline; 2]);
    assert_eq!(source.count(), 0);

    // Two requests: the program, then too little for a search and a page.
    let short = Engine::new(&mut store, &source, config(2)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&short), [WaveLookup::SkippedBudget; 2]);
    assert_eq!(source.requests(), ["program stellar"]);

    // With the program cached, two requests serve org/alpha#1 (search,
    // first page) and stop before org/beta's listing.
    let partly = Engine::new(&mut store, &source, config(2)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(
        kinds(&partly),
        [WaveLookup::Fetched, WaveLookup::SkippedBudget]
    );
    // org/beta's UUID was learned from the same search: the rest is one page.
    let rest = Engine::new(&mut store, &source, config(1)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&rest), [WaveLookup::Cached, WaveLookup::Fetched]);
    assert_eq!(source.count(), 4);
    Ok(())
}

#[test]
fn fresh_relists_and_forgets_an_issue_removed_from_wave() -> Result<()> {
    let mut store = Store::memory()?;
    let wanted = references(&[("org/beta", 7)]);
    let source = Source::default();
    Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert!(store.cached_issue_by_github("org/beta", 7)?.is_some());

    let removed = Source {
        removed: vec![7],
        ..Source::default()
    };
    // Without --fresh the cached record answers.
    let cached = Engine::new(&mut store, &removed, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&cached), [WaveLookup::Cached]);
    assert_eq!(removed.count(), 0);
    // --fresh lists the repository again (the program too), and the issue
    // is gone: it is no longer served from the cache.
    let fresh = Engine::new(&mut store, &removed, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Fresh,
    )?;
    assert_eq!(kinds(&fresh), [WaveLookup::NotInWave]);
    assert_eq!(
        removed.requests(),
        ["program stellar", "issues beta-id None"]
    );
    assert!(store.cached_issue_by_github("org/beta", 7)?.is_none());

    // --fresh that cannot refresh keeps showing what is cached.
    let mut store = Store::memory()?;
    Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    let stuck = Engine::new(&mut store, &source, config(1)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Fresh,
    )?;
    assert_eq!(kinds(&stuck), [WaveLookup::Cached]);
    assert!(stuck.results[0].1.is_some());
    assert!(
        stuck
            .warnings
            .iter()
            .any(|w| w.contains("could not be refreshed")),
        "{:?}",
        stuck.warnings
    );
    Ok(())
}
