//! `Engine::issues_by_github`: the Wave records of GitHub issues, batched
//! per repository, against a made-up Wave source. No test reaches the
//! network.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use wave_core::engine::{Engine, EngineConfig, Freshness, WaveLookup};
use wave_core::source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource};
use wave_core::store::Store;

const PROGRAM: &str = "program-id";
const HISTORY_TITLE: &str = "build: recover `asset-pack` in `nightly.yml` (v2)";

/// Repository `org/alpha` (UUID `alpha-id`) holds Wave issues #1 and #2,
/// one per page; `org/beta` (`beta-id`) holds #7; `org/hidden`
/// (`hidden-id`) holds #4 and #5 but Wave's repository search never lists
/// it. `elsewhere/repo` is not in the program. Every Wave issue is titled
/// `Issue N`, as on GitHub. Every request is recorded.
#[derive(Default)]
struct Source {
    requests: RefCell<Vec<String>>,
    /// Wave issues missing from the listings, as if removed from Wave.
    removed: Vec<u64>,
    /// The program has more issues than one page holds.
    big: bool,
    /// The title search for this issue would need another page.
    paged_title: Option<String>,
    /// The repository search gives `org/alpha` an outdated UUID, whose
    /// listing is empty.
    stale: bool,
    /// The listing of `org/beta` counts more issues than it returns.
    short: bool,
    /// The listing of `org/alpha` gives no count.
    uncounted: bool,
    /// Only a title fragment finds the closed issue on a cold cache.
    historical: bool,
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

    fn kept(&self, issues: Vec<Value>) -> Vec<Value> {
        issues
            .into_iter()
            .filter(|issue| {
                !self
                    .removed
                    .contains(&issue["gitHubIssueNumber"].as_u64().unwrap())
            })
            .collect()
    }

    /// Every Wave issue of the program.
    fn program_issues(&self) -> Vec<Value> {
        self.kept(vec![
            wave_issue("org/alpha", "alpha-id", 1),
            wave_issue("org/alpha", "alpha-id", 2),
            wave_issue("org/beta", "beta-id", 7),
            wave_issue("org/hidden", "hidden-id", 4),
            wave_issue("org/hidden", "hidden-id", 5),
        ])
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
        assert_eq!(query.state, None, "every state is listed");
        assert_eq!(query.program_id, PROGRAM);
        if self.historical && query.repo_id.as_deref() != Some("hidden-id") {
            assert_eq!(cursor, None, "no scan beyond the first fragment page");
            let mut wrong_program = wave_issue("org/hidden", "elsewhere-id", 4);
            wrong_program["id"] = json!("foreign-4");
            wrong_program["waveProgramId"] = json!("elsewhere");
            let mut unknown = wrong_program.clone();
            unknown["id"] = json!("unknown-4");
            unknown["waveProgramId"] = Value::Null;
            let mut wrong_repo = wave_issue("other/hidden", "stale-id", 4);
            wrong_repo["id"] = json!("other-4");
            let mut data = vec![
                wrong_program,
                unknown,
                wrong_repo,
                wave_issue("org/hidden", "hidden-id", 6),
            ];
            let kind = match query.search.as_deref() {
                Some(HISTORY_TITLE) => "full title",
                Some("asset-pack") => {
                    assert_eq!(query.limit, 100);
                    assert!(query.repo_id.is_none());
                    assert!(query.sort_by.is_none() && query.sort_order.is_none());
                    let mut closed = wave_issue("Org/Hidden", "hidden-id", 4);
                    closed["title"] = json!(HISTORY_TITLE);
                    closed["state"] = json!("closed");
                    data.extend(self.kept(vec![closed]));
                    "fragment"
                }
                None => query.repo_id.as_deref().unwrap_or("program page"),
                other => panic!("unexpected search {other:?}"),
            };
            self.requests.borrow_mut().push(kind.to_owned());
            // Even a page with as many rows as Wave counted cannot settle
            // absence when its records don't belong to this scope.
            return Ok(Page {
                total: Some(data.len() as u64),
                data,
                next_cursor: (kind == "fragment").then(|| "more".to_owned()),
            });
        }
        let Some(repo_id) = query.repo_id.clone() else {
            if let Some(title) = &query.search {
                // Wave's search by title: fuzzy, so it can return another
                // repository's issue with the same number.
                self.requests.borrow_mut().push(format!("search {title}"));
                let data = self
                    .program_issues()
                    .into_iter()
                    .filter(|issue| issue["title"] == *title)
                    .collect();
                return Ok(Page {
                    data,
                    total: None,
                    next_cursor: (self.paged_title.as_ref() == Some(title) && cursor.is_none())
                        .then(|| "next".to_owned()),
                });
            }
            self.requests
                .borrow_mut()
                .push(format!("program issues {cursor:?}"));
            assert_eq!(cursor, None, "only the first page is read");
            let data = self.program_issues();
            return Ok(Page {
                total: Some(if self.big { 500 } else { data.len() as u64 }),
                data,
                next_cursor: self.big.then(|| "next".to_owned()),
            });
        };
        self.requests
            .borrow_mut()
            .push(format!("issues {repo_id} {cursor:?}"));
        if repo_id.starts_with("unavailable-") {
            bail!("network failure for {repo_id}");
        }
        // Wave counts the issues of org/alpha that it still has.
        let alpha_total = (!self.uncounted).then(|| {
            self.kept(vec![
                wave_issue("org/alpha", "alpha-id", 1),
                wave_issue("org/alpha", "alpha-id", 2),
            ])
            .len() as u64
        });
        let (data, next_cursor, total) = match (repo_id.as_str(), cursor) {
            ("alpha-id", None) => (
                vec![wave_issue("org/alpha", "alpha-id", 1)],
                Some("2"),
                alpha_total,
            ),
            ("alpha-id", Some("2")) => (
                vec![wave_issue("org/alpha", "alpha-id", 2)],
                None,
                alpha_total,
            ),
            ("beta-id", None) => (
                vec![wave_issue("org/beta", "beta-id", 7)],
                None,
                self.short.then_some(2),
            ),
            ("hidden-id", None) => (
                vec![
                    wave_issue("org/hidden", "hidden-id", 5),
                    wave_issue("org/hidden", "hidden-id", 4),
                ],
                None,
                Some(2),
            ),
            ("stale-id", None) => (Vec::new(), None, Some(0)),
            other => panic!("unexpected listing {other:?}"),
        };
        Ok(Page {
            data: self.kept(data),
            total,
            next_cursor: next_cursor.map(str::to_owned),
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Issue>> {
        bail!("issues are looked up by repository or reference")
    }

    fn program_repos(&self, program_id: &str, query: &RepoQuery) -> Result<Page<Value>> {
        assert_eq!(program_id, PROGRAM);
        let search = query.search.clone().unwrap_or_default();
        self.requests.borrow_mut().push(format!("repos {search}"));
        if self.historical {
            return Ok(Page {
                data: vec![json!({
                    "id": "foreign-record", "waveProgramId": "elsewhere",
                    "repo": {"id": "foreign-id", "gitHubRepoFullName": "org/hidden"}
                })],
                total: Some(1),
                next_cursor: None,
            });
        }
        let alpha = if self.stale { "stale-id" } else { "alpha-id" };
        // Wave's fuzzy search also returns near matches, and never
        // org/hidden.
        let data = [("org/alpha", alpha), ("org/beta", "beta-id")]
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

    fn github_issue_title(&self, repo: &str, number: u64) -> Result<Option<String>> {
        self.requests
            .borrow_mut()
            .push(format!("title {repo}#{number}"));
        if self.historical {
            assert_eq!(number, 4, "other issues should share the repository lookup");
            return Ok(Some(HISTORY_TITLE.to_owned()));
        }
        Ok(Some(format!("Issue {number}")))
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
fn closed_issue_uses_one_fragment_page_then_reuses_the_mapping() -> Result<()> {
    let source = Source {
        historical: true,
        ..Source::default()
    };
    let mut store = Store::memory()?;
    for freshness in [Freshness::Default, Freshness::Default, Freshness::Offline] {
        let found = Engine::new(&mut store, &source, config(5)).issue(
            "org/hidden#4",
            freshness,
            "example",
        )?;
        assert!(!found.partial, "{:?}", found.warnings);
        assert_eq!(found.data.unwrap()["state"], "closed");
        assert_eq!(
            source.requests(),
            [
                "program example",
                "title org/hidden#4",
                "full title",
                "program page",
                "fragment"
            ]
        );
    }

    for stale in [false, true] {
        let mut store = Store::memory()?;
        if stale {
            store.upsert_issue(&wave_issue("org/hidden", "stale-id", 9), chrono::Utc::now())?;
        }
        let source = Source {
            historical: true,
            ..Source::default()
        };
        let wanted = references(&[("org/hidden", 4), ("ORG/Hidden", 5)]);
        for freshness in [Freshness::Default, Freshness::Offline] {
            let lookup = Engine::new(&mut store, &source, config(7))
                .issues_by_github("example", &wanted, freshness)?;
            let how = if freshness == Freshness::Offline {
                WaveLookup::Cached
            } else {
                WaveLookup::Fetched
            };
            assert_eq!(kinds(&lookup), [how, how]);
            assert!(lookup.warnings.is_empty(), "{:?}", lookup.warnings);
            assert_eq!(lookup.results[0].1.as_ref().unwrap()["state"], "closed");
            assert_eq!(lookup.results[1].1.as_ref().unwrap()["id"], "wave-5");
            assert_eq!(
                source.requests(),
                [
                    "program example",
                    if stale {
                        "stale-id"
                    } else {
                        "repos org/hidden"
                    },
                    "title org/hidden#4",
                    "full title",
                    "program page",
                    "fragment",
                    "issues hidden-id None",
                ]
            );
        }
    }
    Ok(())
}

#[test]
fn a_skipped_or_inconclusive_fragment_does_not_cache_absence() -> Result<()> {
    use WaveLookup::*;
    let mut store = Store::memory()?;
    let mut source = Source {
        historical: true,
        ..Source::default()
    };
    let missing = Engine::new(&mut store, &source, config(4)).issue(
        "org/hidden#4",
        Freshness::Default,
        "example",
    )?;
    assert!(missing.data.is_none() && missing.partial);
    assert_eq!(source.count(), 4);
    let found = Engine::new(&mut store, &source, config(4)).issue(
        "org/hidden#4",
        Freshness::Default,
        "example",
    )?;
    assert_eq!(found.data.unwrap()["state"], "closed");

    // The program page also answers another reference at the exact cap.
    let mut store = Store::memory()?;
    source.requests.borrow_mut().clear();
    let wanted = references(&[("org/hidden", 4), ("org/hidden", 6)]);
    let lookup = Engine::new(&mut store, &source, config(5)).issues_by_github(
        "example",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [SkippedBudget, Fetched]);
    assert_eq!(source.count(), 5);

    let mut store = Store::memory()?;
    source.removed = vec![4];
    let wanted = &wanted[..1];
    let lookup = Engine::new(&mut store, &source, config(10)).issues_by_github(
        "example",
        wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [Error]);
    assert!(lookup.warnings.join(" ").contains("title fragment"));
    let offline = Engine::new(&mut store, &source, config(10)).issues_by_github(
        "example",
        wanted,
        Freshness::Offline,
    )?;
    assert_eq!(kinds(&offline), [SkippedOffline]);
    source.removed.clear();
    let retry = Engine::new(&mut store, &source, config(5)).issues_by_github(
        "example",
        wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&retry), [Fetched]);
    Ok(())
}

#[test]
fn fresh_reuses_the_program_and_keeps_each_failed_rows_timestamp_and_reason() -> Result<()> {
    use WaveLookup::*;
    let mut store = Store::memory()?;
    let source = Source::default();
    let old = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let mut wanted = references(&[
        ("org/alpha", 1),
        ("org/hidden", 4),
        ("org/alpha", 2),
        ("org/hidden", 5),
    ]);
    for issue in source.program_issues() {
        store.upsert_issue(&issue, old)?;
    }
    for n in 10..34 {
        let repo = format!("org/unavailable-{n}");
        let issue = wave_issue(&repo, &format!("unavailable-{n}"), n);
        store.upsert_issue(&issue, old)?;
        wanted.push((repo, n));
    }

    // One program read for wave selection. Two pages for alpha and one
    // for both hidden issues leave four attempted requests before the cap.
    let mut engine = Engine::new(&mut store, &source, config(8));
    let program = engine.program("stellar", Freshness::Fresh)?;
    let lookup = engine.issues_by_github_detailed(
        "stellar",
        program.data["id"].as_str(),
        &wanted,
        Freshness::Fresh,
    )?;
    assert_eq!(
        source.requests(),
        [
            "program stellar",
            "issues alpha-id None",
            "issues alpha-id Some(\"2\")",
            "issues hidden-id None",
            "issues unavailable-10 None",
            "issues unavailable-11 None",
            "issues unavailable-12 None",
            "issues unavailable-13 None",
        ]
    );
    assert_eq!(lookup.results.len(), 28);
    assert!(lookup.warnings.join(" ").contains("network failure"));
    for (index, row) in lookup.results.iter().enumerate() {
        assert_eq!(row.issue.as_ref().unwrap()["points"], 10 * wanted[index].1);
        if index < 4 {
            assert_eq!(row.how, Fetched);
            assert!(row.fetched_at.unwrap() > old);
            assert_eq!(row.fallback, None);
        } else {
            assert_eq!(row.how, Cached);
            assert_eq!(row.fetched_at, Some(old));
            assert_eq!(
                row.fallback,
                Some(if index < 8 { Error } else { SkippedBudget })
            );
        }
    }
    for freshness in [Freshness::Offline, Freshness::Default] {
        let again = Engine::new(&mut store, &source, config(8))
            .issues_by_github_detailed("stellar", None, &wanted, freshness)?;
        for (row, previous) in again.results.iter().zip(&lookup.results) {
            assert_eq!(row.how, Cached);
            assert_eq!(row.issue, previous.issue);
            assert_eq!(row.fetched_at, previous.fetched_at);
            assert_eq!(row.fallback, None);
        }
    }
    assert_eq!(source.count(), 8);
    Ok(())
}

#[test]
fn reference_searches_report_the_served_time_only_for_real_records() -> Result<()> {
    for by_title in [false, true] {
        let mut store = Store::memory()?;
        let source = Source::default();
        let wanted = if by_title {
            references(&[("org/hidden", 4)])
        } else {
            // A miss loads the complete program page, which also answers #4.
            references(&[("org/hidden", 99), ("org/hidden", 4)])
        };
        let lookup = Engine::new(&mut store, &source, config(8)).issues_by_github_detailed(
            "stellar",
            Some(PROGRAM),
            &wanted,
            Freshness::Fresh,
        )?;
        if !by_title {
            let absent = &lookup.results[0];
            assert_eq!(absent.how, WaveLookup::NotInWave);
            assert_eq!(absent.fetched_at, None);
            assert_eq!(absent.fallback, None);
        }
        let found = lookup.results.last().unwrap();
        let cached = store.cached_issue_by_github("org/hidden", 4)?.unwrap();
        assert_eq!(found.how, WaveLookup::Fetched);
        assert_eq!(found.fetched_at, Some(cached.fetched_at));
        assert_eq!(found.fallback, None);
        assert_eq!(source.count(), if by_title { 3 } else { 4 });
    }
    Ok(())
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
    // The search misses elsewhere/repo, which proves nothing: its issue is
    // looked up by title, then in the program's only page of issues, which
    // lacks it but answers org/beta#7 too.
    assert_eq!(
        source.requests(),
        [
            "program stellar",
            "repos org/alpha",
            "issues alpha-id None",
            "issues alpha-id Some(\"2\")",
            "repos elsewhere/repo",
            "title elsewhere/repo#3",
            "search Issue 3",
            "program issues None",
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
    assert_eq!(source.count(), 8);
    assert!(store.cached_issue_by_github("org/alpha", 1)?.is_some());
    Ok(())
}

#[test]
fn a_repository_the_search_misses_is_resolved_by_reference() -> Result<()> {
    use WaveLookup::*;
    // The program has one page of issues: #7 is proven absent from it.
    let mut store = Store::memory()?;
    let source = Source::default();
    let wanted = references(&[("org/hidden", 7), ("org/hidden", 4), ("org/hidden", 5)]);
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [NotInWave, Fetched, Fetched]);
    assert!(lookup.warnings.is_empty(), "{:?}", lookup.warnings);
    assert_eq!(lookup.results[1].1.as_ref().unwrap()["id"], "wave-4");
    assert_eq!(
        source.requests(),
        [
            "program stellar",
            "repos org/hidden",
            // The title search returns org/beta#7, which is not org/hidden#7.
            "title org/hidden#7",
            "search Issue 7",
            // The same program page finds both #4 and #5.
            "program issues None",
        ]
    );
    assert!(store.cached_issue_by_github("org/hidden", 4)?.is_some());
    assert!(store.cached_issue_by_github("org/hidden", 5)?.is_some());
    let again = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Offline,
    )?;
    assert_eq!(kinds(&again), [NotInWave, Cached, Cached]);

    // In a program with more issues than one page, nothing proves #7
    // absent: it is an error that names the command to try, and the
    // program's first page is read once.
    let mut store = Store::memory()?;
    let source = Source {
        big: true,
        ..Source::default()
    };
    let wanted = references(&[("org/hidden", 7), ("org/hidden", 8), ("org/alpha", 1)]);
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [Error, Error, Fetched]);
    let warnings = lookup.warnings.join("\n");
    assert!(
        warnings.contains("could not find org/hidden#7 on Wave")
            && warnings.contains("Wave's repository search did not list org/hidden")
            && warnings.contains("`dwave issue show org/hidden#7`")
            && warnings.contains("`dwave issue show org/hidden#8`"),
        "{warnings}"
    );
    assert_eq!(
        source
            .requests()
            .iter()
            .filter(|request| request.starts_with("program issues"))
            .count(),
        1
    );
    assert!(store.cached_issue_by_github("org/alpha", 1)?.is_some());

    // Out of budget, the reference lookup is skipped, not an error.
    let mut store = Store::memory()?;
    let source = Source::default();
    let lookup = Engine::new(&mut store, &source, config(3)).issues_by_github(
        "stellar",
        &references(&[("org/hidden", 4), ("org/hidden", 5)]),
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [SkippedBudget, SkippedBudget]);
    assert_eq!(source.requests(), ["program stellar", "repos org/hidden"]);
    Ok(())
}

#[test]
fn program_page_hits_survive_exhaustion_in_this_and_later_repositories() -> Result<()> {
    use WaveLookup::*;
    for big in [true, false] {
        let mut store = Store::memory()?;
        let source = Source {
            big,
            ..Source::default()
        };
        let wanted = references(&[
            ("org/hidden", 99),
            ("org/hidden", 98),
            ("org/hidden", 4),
            ("org/alpha", 1),
            ("elsewhere/repo", 2),
        ]);
        let lookup = Engine::new(&mut store, &source, config(5)).issues_by_github(
            "stellar",
            &wanted,
            Freshness::Fresh,
        )?;
        assert_eq!(source.count(), 5);
        assert_eq!(
            kinds(&lookup),
            if big {
                [Error, SkippedBudget, Fetched, Fetched, SkippedBudget]
            } else {
                [NotInWave, NotInWave, Fetched, Fetched, NotInWave]
            }
        );
    }
    Ok(())
}

#[test]
fn title_pagination_denied_after_partial_program_page_keeps_budget_reason() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Source {
        big: true,
        paged_title: Some("Issue 98".into()),
        ..Source::default()
    };
    let old = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let mut cached = wave_issue("org/hidden", "hidden-id", 98);
    cached["repo"]["id"] = Value::Null;
    store.upsert_issue(&cached, old)?;
    let wanted = references(&[("org/hidden", 99), ("org/hidden", 98), ("org/beta", 7)]);
    let lookup = Engine::new(&mut store, &source, config(6)).issues_by_github_detailed(
        "stellar",
        Some(PROGRAM),
        &wanted,
        Freshness::Fresh,
    )?;
    assert_eq!(
        source.requests(),
        [
            "repos org/hidden",
            "title org/hidden#99",
            "search Issue 99",
            "program issues None",
            "title org/hidden#98",
            "search Issue 98",
        ]
    );
    assert_eq!(lookup.results[0].how, WaveLookup::Error);
    let kept = &lookup.results[1];
    assert_eq!(kept.how, WaveLookup::Cached);
    assert_eq!(kept.fallback, Some(WaveLookup::SkippedBudget));
    assert_eq!(kept.fetched_at, Some(old));
    assert_eq!(kept.issue.as_ref(), Some(&cached));
    assert_eq!(lookup.results[2].how, WaveLookup::Fetched);
    Ok(())
}

#[test]
fn absences_recorded_from_a_repository_search_miss_are_not_trusted() -> Result<()> {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("old-absence-{}-{unique}", std::process::id()))
        .join("cache.db");
    let mut store = Store::open(&path)?;
    let source = Source::default();
    // Cache the program record.
    Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &references(&[("org/beta", 7)]),
        Freshness::Default,
    )?;
    // A record an earlier version saved when the repository search missed
    // org/hidden, which is in the program.
    let now = chrono::Utc::now().timestamp_millis();
    rusqlite::Connection::open(&path)?.execute(
        "INSERT INTO repo_listings VALUES (?1, ?2, ?3)",
        rusqlite::params![
            format!("wave-absent:{PROGRAM}:org/hidden#4"),
            json!({ "repo": "org/hidden", "number": 4 }).to_string(),
            now,
        ],
    )?;
    let wanted = references(&[("org/hidden", 4)]);
    let offline = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Offline,
    )?;
    assert_eq!(kinds(&offline), [WaveLookup::SkippedOffline]);
    let online = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&online), [WaveLookup::Fetched]);
    assert_eq!(online.results[0].1.as_ref().unwrap()["id"], "wave-4");
    Ok(())
}

#[test]
fn a_listing_that_cannot_prove_absence_does_not() -> Result<()> {
    use WaveLookup::*;
    // The search gives org/alpha a UUID whose listing is empty: it says
    // nothing about #99, and #1 is found by reference, which caches the
    // repository's current UUID.
    let mut store = Store::memory()?;
    let source = Source {
        big: true,
        stale: true,
        ..Source::default()
    };
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &references(&[("org/alpha", 99), ("org/alpha", 1)]),
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [Error, Fetched]);
    assert!(
        lookup
            .warnings
            .join("\n")
            .contains("`dwave issue show org/alpha#99`"),
        "{:?}",
        lookup.warnings
    );
    let source = Source::default();
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &references(&[("org/alpha", 99)]),
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [NotInWave]);
    assert_eq!(
        source.requests(),
        ["issues alpha-id None", "issues alpha-id Some(\"2\")"]
    );

    // A listing shorter than Wave's own count proves nothing either.
    let mut store = Store::memory()?;
    let source = Source {
        big: true,
        short: true,
        ..Source::default()
    };
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &references(&[("org/beta", 8)]),
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [Error]);

    // So does a listing without Wave's count.
    let mut store = Store::memory()?;
    let source = Source {
        big: true,
        uncounted: true,
        ..Source::default()
    };
    let lookup = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &references(&[("org/alpha", 99)]),
        Freshness::Default,
    )?;
    assert_eq!(kinds(&lookup), [Error]);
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
    let wanted = references(&[("org/alpha", 2)]);
    let source = Source::default();
    Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert!(store.cached_issue_by_github("org/alpha", 2)?.is_some());

    let removed = Source {
        removed: vec![2],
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
    // is gone: the newer absence, not the cached record, answers.
    let fresh = Engine::new(&mut store, &removed, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Fresh,
    )?;
    assert_eq!(kinds(&fresh), [WaveLookup::NotInWave]);
    assert_eq!(
        removed.requests(),
        [
            "program stellar",
            "issues alpha-id None",
            "issues alpha-id Some(\"2\")"
        ]
    );
    let again = Engine::new(&mut store, &removed, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Default,
    )?;
    assert_eq!(kinds(&again), [WaveLookup::NotInWave]);
    assert_eq!(removed.count(), 3);

    // --fresh that cannot refresh keeps showing what is cached.
    let wanted = references(&[("org/beta", 7)]);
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

#[test]
fn a_cached_record_of_another_program_is_a_miss() -> Result<()> {
    use WaveLookup::*;
    let mut store = Store::memory()?;
    let source = Source::default();
    // org/alpha#1 was cached while another program was selected.
    let mut elsewhere = wave_issue("org/alpha", "alpha-id", 1);
    elsewhere["id"] = json!("other-wave-1");
    elsewhere["waveProgramId"] = json!("other-program");
    elsewhere["points"] = json!(999);
    store.upsert_issue(&elsewhere, chrono::Utc::now())?;
    let wanted = references(&[("org/alpha", 1)]);

    // Without the selected program cached, the record cannot be checked.
    let unknown = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Offline,
    )?;
    assert_eq!(kinds(&unknown), [SkippedOffline]);
    assert_eq!(unknown.results[0].1, None);

    // With it cached, the other program's record is still not this one's.
    Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &references(&[("org/beta", 7)]),
        Freshness::Default,
    )?;
    let offline = Engine::new(&mut store, &source, config(50)).issues_by_github(
        "stellar",
        &wanted,
        Freshness::Offline,
    )?;
    assert_eq!(kinds(&offline), [SkippedOffline]);
    assert_eq!(offline.results[0].1, None);

    // Online, the selected program's record is fetched, then cached.
    for (freshness, how) in [(Freshness::Default, Fetched), (Freshness::Offline, Cached)] {
        let lookup = Engine::new(&mut store, &source, config(50))
            .issues_by_github("stellar", &wanted, freshness)?;
        assert_eq!(kinds(&lookup), [how]);
        let record = lookup.results[0].1.as_ref().unwrap();
        assert_eq!(record["id"], "wave-1");
        assert_eq!(record["waveProgramId"], PROGRAM);
        assert_eq!(record["points"], 10);
    }
    Ok(())
}
