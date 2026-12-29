use anyhow::Result;
use chrono::{TimeDelta, Utc};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;
use wave_core::engine::{
    Engine, EngineConfig, Freshness, Listing, ListingOptions, RepoListing, RepoOptions, WaveLookup,
};
use wave_core::filter::{Bound, Bounds, EstimateBasis, Filter, Measured, Mode, NextSync, Sort};
use wave_core::repos::{available_filter, RepoOrder, AVAILABLE_FIELD};
use wave_core::source::{BudgetExhausted, Page, RemoteQuery, RepoQuery, WaveSource};
use wave_core::store::Store;

const PROGRAM: &str = "program";
const REPO: &str = "owner/repo";

enum Reply {
    Program,
    ProgramRef(&'static str, &'static str),
    Title(String),
    BeforeListing(Box<dyn FnOnce() -> Result<()>>),
    Listing {
        limit: u32,
        cursor: Option<&'static str>,
        search: Option<&'static str>,
        page: Page<Value>,
    },
    Issue(Option<Value>),
    Repos {
        search: Option<&'static str>,
        page_number: u32,
        limit: u32,
        page: Page<Value>,
    },
    RepoBudget,
    RepoError,
}

/// Scripted replies plus every listing query the engine sent.
struct Fixture(RefCell<VecDeque<Reply>>, RefCell<Vec<RemoteQuery>>);

impl Fixture {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self(
            RefCell::new(replies.into_iter().collect()),
            RefCell::default(),
        )
    }

    fn repo_ids(&self) -> Vec<Option<String>> {
        self.1
            .borrow()
            .iter()
            .map(|query| query.repo_id.clone())
            .collect()
    }

    fn next(&self) -> Reply {
        self.0
            .borrow_mut()
            .pop_front()
            .expect("unexpected API request")
    }

    fn complete(&self) {
        assert!(self.0.borrow().is_empty(), "missing expected API request");
    }

    fn queries(&self) -> Vec<RemoteQuery> {
        self.1.borrow().clone()
    }
}

impl WaveSource for Fixture {
    fn program(&self, slug: &str) -> Result<Value> {
        let (expected, id) = match self.next() {
            Reply::Program => ("stellar", PROGRAM),
            Reply::ProgramRef(slug, id) => (slug, id),
            _ => panic!("expected a different API request"),
        };
        assert_eq!(slug, expected);
        Ok(json!({"id": id, "futureField": "preserved"}))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
        panic!("unexpected waves API request");
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Value>> {
        let reply = match self.next() {
            Reply::BeforeListing(action) => {
                action()?;
                self.next()
            }
            other => other,
        };
        let Reply::Listing {
            limit,
            cursor: expected,
            search,
            page,
        } = reply
        else {
            panic!("expected a different API request");
        };
        assert_eq!(query.program_id, PROGRAM);
        assert_eq!(query.limit, limit);
        assert_eq!(query.search.as_deref(), search);
        assert_eq!(cursor, expected);
        self.1.borrow_mut().push(query.clone());
        Ok(page)
    }

    fn program_repos(&self, program_id: &str, query: &RepoQuery) -> Result<Page<Value>> {
        assert_eq!(program_id, PROGRAM);
        match self.next() {
            Reply::Repos {
                search,
                page_number,
                limit,
                page,
            } => {
                assert_eq!(query.search.as_deref(), search);
                assert_eq!(query.page, page_number);
                assert_eq!(query.limit, limit);
                Ok(page)
            }
            Reply::RepoBudget => Err(BudgetExhausted.into()),
            Reply::RepoError => anyhow::bail!("HTTP 500 from Wave API"),
            _ => panic!("expected a different API request"),
        }
    }

    fn issue(&self, _: &str) -> Result<Option<Value>> {
        let Reply::Issue(issue) = self.next() else {
            panic!("expected a different API request");
        };
        Ok(issue)
    }

    fn github_issue_title(&self, repo: &str, number: u64) -> Result<Option<String>> {
        assert!(repo.eq_ignore_ascii_case(REPO));
        assert_eq!(number, 7);
        let Reply::Title(title) = self.next() else {
            panic!("expected a different API request");
        };
        Ok(Some(title))
    }
}

fn page(
    limit: u32,
    cursor: Option<&'static str>,
    next: Option<&str>,
    total: u64,
    data: Vec<Value>,
) -> Reply {
    Reply::Listing {
        limit,
        cursor,
        search: None,
        page: Page {
            data,
            total: Some(total),
            next_cursor: next.map(str::to_owned),
        },
    }
}

fn issue(id: &str, points: u32, pr: bool, updated_at: &str) -> Value {
    json!({
        "id": id,
        "waveProgramId": PROGRAM,
        "state": "open",
        "points": points,
        "title": "Test issue",
        "updatedAt": updated_at,
        "createdAt": updated_at,
        "assignedApplicant": null,
        "assignees": [],
        "prLink": pr.then_some("https://github.com/owner/repo/pull/2"),
        "pendingApplicationsCount": 0,
        "repo": {"gitHubRepoFullName": REPO},
        "gitHubIssueNumber": 7,
        "unknownServerField": {"kept": true}
    })
}

const RECENT: &str = "2026-11-24T16:00:00Z";

#[test]
fn title_search_keeps_rows_from_a_sync_that_learns_the_repository_id() -> Result<()> {
    let mut store = Store::memory()?;
    let row = repo_issue("match", 1);
    let source = Fixture::new([
        Reply::Program,
        Reply::RepoBudget,
        page(1, None, None, 100, vec![row.clone()]),
        page(100, None, Some("next"), 101, vec![row]),
    ]);
    let mut engine = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 4,
            ..EngineConfig::default()
        },
    );
    let filter = Filter {
        repos: vec![REPO.into()],
        search: Some("test".into()),
        ..Filter::default()
    };
    let result = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            freshness: Freshness::Fresh,
            ..ListingOptions::default()
        },
    )?;
    assert!(result.partial);
    assert!(!result.total_exact);
    assert_eq!(ids(&result), ["match"]);
    assert_eq!(result.plan.remote.repo_id, None);
    source.complete();
    Ok(())
}

fn ids(list: &Listing) -> Vec<&str> {
    list.data
        .iter()
        .map(|issue| issue["id"].as_str().unwrap())
        .collect()
}

#[test]
fn title_search_fresh_restarts_a_budget_paused_scan_for_another_keyword() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            100,
            None,
            Some("old cursor"),
            12,
            vec![titled("old-a", "Y"), titled("old-b", "Y")],
        ),
        Reply::Program,
        Reply::Program,
        page(
            100,
            None,
            Some("new cursor"),
            12,
            vec![titled("new-a", "Y")],
        ),
        page(100, Some("new cursor"), None, 2, vec![titled("new-b", "Y")]),
    ]);
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let filter = Filter {
        search: Some("X".into()),
        ..Filter::default()
    };
    let old = Engine::new(&mut store, &source, tight.clone()).list("stellar", &filter, options)?;
    assert!(old.partial);
    let other = Filter {
        search: Some("Y".into()),
        ..filter
    };
    let refresh = ListingOptions {
        freshness: Freshness::Fresh,
        ..options
    };
    let program_only = EngineConfig {
        max_requests: 1,
        ..tight
    };
    let fallback =
        Engine::new(&mut store, &source, program_only).list("stellar", &other, refresh)?;
    assert_eq!(ids(&fallback), ["old-a"]);
    assert!(fallback.partial);
    let fresh = Engine::new(&mut store, &source, tight).list("stellar", &other, refresh)?;
    assert_eq!(ids(&fresh), ["new-a"]);
    assert!(fresh.partial);
    let resumed = Engine::new(&mut store, &source, EngineConfig::default())
        .list("stellar", &other, options)?;
    assert_eq!(ids(&resumed), ["new-a"]);
    assert_eq!(resumed.total, 2);
    assert!(resumed.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn title_search_reuses_a_warm_paused_prefix_and_refreshes_when_its_matches_expire() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            100,
            None,
            Some("two"),
            12,
            vec![titled("old-a", "Y"), titled("old-b", "Y")],
        ),
        page(100, Some("two"), Some("three"), 12, Vec::new()),
        page(100, None, None, 1, vec![titled("new-a", "Y")]),
    ]);
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let x = Filter {
        search: Some("X".into()),
        ..Filter::default()
    };
    let y = Filter {
        search: Some("Y".into()),
        ..Filter::default()
    };
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let mut first = Engine::new(&mut store, &source, tight);
    assert!(first.list("stellar", &x, options)?.partial);
    let plain = first.explain("stellar", &Filter::default(), options)?;
    assert_eq!(
        (plain.next_sync, plain.fresh),
        (Some(NextSync::Cached), Some(true))
    );
    let warm = first.explain("stellar", &y, options)?;
    assert_eq!(warm.next_sync, Some(NextSync::Cached));
    assert_eq!(warm.fresh, Some(true));
    assert_eq!(ids(&first.list("stellar", &y, options)?), ["old-a"]);
    assert_eq!(
        first.explain("stellar", &x, options)?.next_sync,
        Some(NextSync::Pages)
    );

    let expired = EngineConfig {
        max_requests: 1,
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    // X still needs more rows, so its paused scan can continue after the TTL.
    let resumed = Engine::new(&mut store, &source, expired.clone()).list("stellar", &x, options)?;
    assert!(resumed.partial);
    // The expired prefix already fills Y's page. Start at the head for current matches.
    let refreshed = Engine::new(&mut store, &source, expired).list("stellar", &y, options)?;
    assert_eq!(ids(&refreshed), ["new-a"]);
    assert!(refreshed.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn title_search_counts_unique_current_members_when_cursor_pages_repeat_issues() -> Result<()> {
    let mut store = Store::memory()?;
    let mut older = titled("cached", "needle");
    older["updatedAt"] = json!("2020-01-01T00:00:00Z");
    store.upsert_issue(&titled("cached", "unrelated"), Utc::now())?;
    let mut renamed = titled("renamed", "unrelated");
    renamed["updatedAt"] = json!("2030-01-01T00:00:00Z");
    let mut foreign = titled("foreign", "needle");
    foreign["waveProgramId"] = json!("other");
    let source = Fixture::new([
        Reply::Program,
        page(
            100,
            None,
            Some("two"),
            25,
            vec![older, foreign, titled("renamed", "needle")],
        ),
        page(
            100,
            Some("two"),
            Some("three"),
            25,
            vec![renamed, titled("a", "needle"), titled("a", "needle")],
        ),
        page(
            100,
            Some("three"),
            Some("four"),
            25,
            vec![titled("b", "needle")],
        ),
    ]);
    let filter = Filter {
        search: Some("needle".into()),
        ..Filter::default()
    };
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default())
        .list("stellar", &filter, options)?;
    assert_eq!(ids(&listing), ["a"]);
    assert_eq!(listing.total, 2);
    assert!(!listing.total_exact);
    assert!(!listing.partial);
    source.complete();
    Ok(())
}

#[test]
fn title_search_sees_another_connection_refresh_a_previously_matched_issue() -> Result<()> {
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("search-{}-{unique}", std::process::id()))
        .join("cache.db");
    let mut store = Store::open(&path)?;
    let mut writer = Store::open(&path)?;
    let source = Fixture::new([
        Reply::Program,
        page(100, None, Some("two"), 8, vec![titled("a", "needle")]),
        Reply::BeforeListing(Box::new(move || {
            writer.upsert_issue(&titled("a", "renamed"), Utc::now())
        })),
        page(
            100,
            Some("two"),
            Some("three"),
            8,
            vec![titled("b", "needle")],
        ),
        page(100, Some("three"), None, 3, vec![titled("c", "needle")]),
    ]);
    let filter = Filter {
        search: Some("needle".into()),
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions {
            limit: 1,
            ..ListingOptions::default()
        },
    )?;
    assert_eq!(ids(&listing), ["b"]);
    assert_eq!(listing.total, 2);
    assert!(listing.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn passthrough_extends_cached_prefix_and_repeats_without_requests() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 10, false, RECENT);
    let b = issue("b", 10, false, RECENT);
    let c = issue("c", 10, false, RECENT);
    let d = issue("d", 10, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(2, None, Some("page2"), 4, vec![a, b.clone()]),
        page(2, Some("page2"), Some("page3"), 4, vec![b, c]),
        page(1, Some("page3"), None, 4, vec![d]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filters = Filter::default();
    let mut options = ListingOptions {
        limit: 2,
        ..ListingOptions::default()
    };
    let first = engine.list("stellar", &filters, options)?;
    assert_eq!(first.plan.mode, Mode::Passthrough);
    assert_eq!(first.total, 4);
    assert_eq!(ids(&first), ["a", "b"]);
    assert_eq!(ids(&engine.list("stellar", &filters, options)?), ["a", "b"]);
    options.page = 2;
    assert_eq!(ids(&engine.list("stellar", &filters, options)?), ["c", "d"]);
    options.freshness = Freshness::Offline;
    let offline = engine.list("stellar", &filters, options)?;
    assert!(!offline.partial);
    assert_eq!(ids(&offline), ["c", "d"]);
    assert_eq!(offline.data[0]["unknownServerField"]["kept"], true);
    source.complete();
    Ok(())
}

#[test]
fn completed_full_sync_marks_departures_only_in_its_scope() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 5, false, RECENT);
    let b = issue("b", 5, false, RECENT);
    let a_with_pr = issue("a", 5, true, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![a.clone()]),
        page(100, None, None, 2, vec![a, b.clone()]),
        page(1, None, None, 1, vec![a_with_pr.clone()]),
        page(100, None, None, 1, vec![a_with_pr]),
        page(1, None, None, 1, vec![b.clone()]),
        page(100, None, None, 1, vec![b]),
    ]);
    let absent = Filter {
        has_pr: Some(false),
        ..Filter::default()
    };
    let present = Filter {
        has_pr: Some(true),
        ..Filter::default()
    };
    let scope = ListingOptions {
        sync: true,
        ..ListingOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    assert_eq!(ids(&engine.list("stellar", &absent, scope)?), ["a", "b"]);
    assert_eq!(ids(&engine.list("stellar", &present, scope)?), ["a"]);
    assert_eq!(ids(&engine.list("stellar", &absent, scope)?), ["b"]);
    assert_eq!(
        ids(&engine.list(
            "stellar",
            &absent,
            ListingOptions {
                full: true,
                ..scope
            }
        )?),
        ["b"]
    );
    assert_eq!(ids(&engine.list("stellar", &present, scope)?), ["a"]);
    source.complete();
    assert_eq!(store.stats()?.stale_memberships, 1);
    assert!(store.cached_issue("a")?.is_some());
    Ok(())
}

#[test]
fn points_sort_applies_after_all_pages_and_deduplicates() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 10, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 101, vec![a.clone()]),
        page(100, None, Some("next"), 101, vec![a.clone()]),
        page(
            100,
            Some("next"),
            None,
            101,
            vec![
                a,
                // Equal points: the more recently updated issue comes first,
                // whatever the IDs.
                issue("z", 500, false, RECENT),
                issue("c", 500, false, "2026-11-20T16:00:00Z"),
            ],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let mut options = ListingOptions {
        sort: Sort::Points,
        limit: 1,
        ..ListingOptions::default()
    };
    let result = engine.list("stellar", &Filter::default(), options)?;
    assert_eq!(result.plan.mode, Mode::ScopedSync);
    assert_eq!(result.total, 3);
    assert_eq!(ids(&result), ["z"]);
    options.page = 2;
    assert_eq!(
        ids(&engine.list("stellar", &Filter::default(), options)?),
        ["c"]
    );
    source.complete();
    Ok(())
}

#[test]
fn duplicate_cursor_rows_keep_the_newest_issue_payload() -> Result<()> {
    let mut store = Store::memory()?;
    let newer = issue("a", 50, false, RECENT);
    let older = issue("a", 1, false, "2026-11-24T15:59:59Z");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, Some("probe"), 101, vec![newer.clone()]),
        page(100, None, Some("next"), 101, vec![newer.clone()]),
        page(
            100,
            Some("next"),
            None,
            101,
            vec![older, issue("b", 25, false, RECENT)],
        ),
    ]);
    let options = ListingOptions {
        sort: Sort::Points,
        ..ListingOptions::default()
    };
    let listed = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &Filter::default(),
        options,
    )?;
    assert_eq!(ids(&listed), ["a", "b"]);
    assert_eq!(store.cached_issue("a")?.unwrap().data, newer);
    source.complete();
    Ok(())
}

#[test]
fn interrupted_full_sync_resumes_before_marking_departures_stale() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 10, false, RECENT);
    let b = issue("b", 10, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![a.clone()]),
        page(100, None, None, 2, vec![a, b.clone()]),
        page(1, None, None, 100, vec![b.clone()]),
        page(100, None, Some("resume-here"), 101, vec![b]),
        page(
            100,
            Some("resume-here"),
            None,
            2,
            vec![issue("c", 20, false, RECENT)],
        ),
    ]);
    let filters = Filter {
        pending: Some(Bounds {
            min: Some(0),
            max: Some(0),
        }),
        ..Filter::default()
    };
    let initial = EngineConfig::default();
    let mut options = ListingOptions::default();
    let result =
        Engine::new(&mut store, &source, initial.clone()).list("stellar", &filters, options)?;
    assert_eq!(ids(&result), ["a", "b"]);
    options.full = true;
    let constrained = EngineConfig {
        max_requests: 2,
        ..initial.clone()
    };
    let result =
        Engine::new(&mut store, &source, constrained).list("stellar", &filters, options)?;
    assert!(result.partial);
    assert_eq!(ids(&result), ["b"]);
    assert_eq!(store.stats()?.stale_memberships, 0);
    options.full = false;
    let resumed = Engine::new(&mut store, &source, initial).list("stellar", &filters, options)?;
    assert!(!resumed.partial);
    assert_eq!(ids(&resumed), ["b", "c"]);
    assert_eq!(store.stats()?.stale_memberships, 1);
    source.complete();
    Ok(())
}

#[test]
fn incremental_sync_uses_full_overlap_pages_and_keeps_newest_watermark() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 10, false, RECENT);
    let older = "2026-11-24T15:49:59Z";
    let mut without_time = issue("no-time", 10, false, older);
    without_time
        .as_object_mut()
        .expect("issue object")
        .remove("updatedAt");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![a.clone()]),
        page(100, None, None, 1, vec![a.clone()]),
        page(
            100,
            None,
            Some("continue"),
            5,
            vec![
                issue("old-but-in-mixed-page", 10, false, older),
                issue("new", 10, false, "2026-11-24T16:01:00Z"),
                a,
            ],
        ),
        page(
            100,
            Some("continue"),
            Some("no-timestamp"),
            5,
            vec![without_time],
        ),
        page(
            100,
            Some("no-timestamp"),
            Some("not-fetched"),
            5,
            vec![issue("too-old", 10, false, older)],
        ),
    ]);
    let config = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let options = ListingOptions {
        sync: true,
        ..ListingOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    engine.list("stellar", &Filter::default(), options)?;
    let result = engine.list("stellar", &Filter::default(), options)?;
    assert!(!result.partial);
    assert_eq!(
        ids(&result),
        ["new", "a", "old-but-in-mixed-page", "no-time"]
    );
    source.complete();
    Ok(())
}

#[test]
fn bounded_first_scope_probe_reports_cost_without_broad_scan() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([Reply::Program, page(1, None, None, 9_000, Vec::new())]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filter = Filter {
        assigned: Some(false),
        ..Filter::default()
    };
    let options = ListingOptions::default();
    let error = engine
        .list("stellar", &filter, options)
        .unwrap_err()
        .to_string();
    // Two of the default 50 requests went to the program and the probe:
    // (2 + 90 + 5) rounded up to a multiple of ten.
    assert!(error.contains("90 page requests"), "{error}");
    assert!(error.contains("with 48 remaining"), "{error}");
    assert!(error.contains("--max-requests 100 "), "{error}");
    assert!(source
        .queries()
        .iter()
        .all(|query| query.assigned_applicant == Some(false)));
    // The probe that run paid for is stored: explain repeats the same hint
    // without a request, and the rerun will not probe again.
    let plan = engine.explain("stellar", &filter, options)?;
    assert_eq!(plan.estimated_requests, Some(90));
    assert_eq!(plan.estimated_issues, Some(9_000));
    assert_eq!(plan.estimate_basis, Some(EstimateBasis::Probe));
    assert_eq!(plan.suggested_max_requests, Some(100));
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!(
        (next.probe, next.pages, next.requests),
        (0, Some(90), Some(90))
    );
    source.complete();
    Ok(())
}

#[test]
fn rerun_after_the_budget_error_does_not_probe_again() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 250, vec![issue("a", 1, false, RECENT)]),
        page(
            100,
            None,
            Some("p2"),
            250,
            vec![issue("a", 1, false, RECENT)],
        ),
        page(
            100,
            Some("p2"),
            Some("p3"),
            250,
            vec![issue("b", 1, false, RECENT)],
        ),
        page(100, Some("p3"), None, 3, vec![issue("c", 1, false, RECENT)]),
    ]);
    let filter = unassigned();
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let error = Engine::new(&mut store, &source, tight.clone())
        .list("stellar", &filter, whole_set())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("3 page requests after the probe, with 0 remaining"),
        "{error}"
    );
    assert!(error.contains("--max-requests 10 "), "{error}");

    // Still too small: the stored probe answers without a request, and the
    // hint keeps room for one probe in case the rerun comes after it expires.
    let error = Engine::new(&mut store, &source, tight)
        .list("stellar", &filter, whole_set())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("3 page requests, with 2 remaining"),
        "{error}"
    );
    assert!(error.contains("--max-requests 10 "), "{error}");
    assert_eq!(source.queries().len(), 1);

    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert!(!listing.partial);
    assert_eq!(ids(&listing), ["a", "b", "c"]);
    let limits: Vec<_> = source.queries().iter().map(|query| query.limit).collect();
    assert_eq!(limits, [1, 100, 100, 100]);
    source.complete();
    Ok(())
}

#[test]
fn points_bounds_compare_numeric_values_without_rounding_in_a_cached_shortlist() -> Result<()> {
    let mut store = Store::memory()?;
    let mut rows = Vec::new();
    for (id, points) in [
        ("below", json!(199.9)),
        ("lower", json!(200.0)),
        ("between", json!(200.5)),
        ("upper", json!(201)),
        ("above", json!(201.1)),
        ("negative", json!(-1.5)),
        ("text", json!("200")),
        ("null", Value::Null),
    ] {
        let mut row = issue(id, 0, false, RECENT);
        row["points"] = points;
        rows.push(row);
    }
    let total = rows.len() as u64;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, total, vec![rows[0].clone()]),
        page(100, None, None, total, rows),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    for (min, max, expected) in [
        (Some(200), Some(201), vec!["upper", "between", "lower"]),
        (Some(201), None, vec!["above", "upper"]),
        (None, Some(200), vec!["lower", "below"]),
    ] {
        let filter = Filter {
            points: Some(Bounds { min, max }),
            ..unassigned()
        };
        let options = ListingOptions {
            sort: Sort::Points,
            ..whole_set()
        };
        let result = engine.list("stellar", &filter, options)?;
        assert_eq!(ids(&result), expected);
        assert!(result.total_exact);
    }
    source.complete();
    Ok(())
}

#[test]
fn unassigned_scope_pushes_wave_predicate_but_still_checks_github_assignees() -> Result<()> {
    let mut store = Store::memory()?;
    let free = issue("free", 300, false, RECENT);
    let mut github_assigned = issue("github-assigned", 400, false, RECENT);
    github_assigned["assignees"] = json!([{"login": "someone"}]);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![free.clone()]),
        page(100, None, None, 2, vec![free, github_assigned]),
    ]);
    let filter = Filter {
        assigned: Some(false),
        ..Filter::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let result = engine.list("stellar", &filter, ListingOptions::default())?;
    assert!(!result.partial);
    assert_eq!(ids(&result), ["free"]);
    assert_eq!(result.plan.remote.assigned_applicant, Some(false));
    assert_eq!(result.plan.local.assigned, Some(false));
    let queries = source.queries();
    assert_eq!(queries.len(), 2);
    assert!(queries
        .iter()
        .all(|query| query.assigned_applicant == Some(false)));
    source.complete();
    Ok(())
}

#[test]
fn incremental_unassigned_sync_sees_newly_assigned_issues() -> Result<()> {
    let mut store = Store::memory()?;
    let free = issue("free", 300, false, RECENT);
    let taken = issue("taken", 400, false, RECENT);
    let mut now_taken = issue("taken", 400, false, "2026-11-24T16:05:00Z");
    now_taken["assignedApplicant"] = json!({"id": "applicant"});
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![free.clone()]),
        page(100, None, None, 2, vec![free.clone(), taken]),
        page(100, None, None, 2, vec![now_taken, free]),
    ]);
    let filter = Filter {
        assigned: Some(false),
        ..Filter::default()
    };
    let config = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    let first = engine.list("stellar", &filter, ListingOptions::default())?;
    assert_eq!(ids(&first), ["free", "taken"]);
    let second = engine.list("stellar", &filter, ListingOptions::default())?;
    assert!(!second.partial);
    assert_eq!(ids(&second), ["free"]);
    let pushed: Vec<_> = source
        .queries()
        .iter()
        .map(|query| query.assigned_applicant)
        .collect();
    // Probe and full page stay narrow; the incremental page reads the
    // broader scope so the newly assigned issue is refreshed.
    assert_eq!(pushed, [Some(false), Some(false), None]);
    source.complete();
    Ok(())
}

#[test]
fn hidden_pr_membership_survives_budget_resume_and_reentry() -> Result<()> {
    let mut store = Store::memory()?;
    let mut hidden = issue("hidden", 100, false, RECENT);
    hidden["pendingApplicationsCount"] = json!(1);
    let mut free = issue("free", 100, false, RECENT);
    free["pendingApplicationsCount"] = json!(1);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![free.clone()]),
        page(100, None, None, 2, vec![free.clone(), hidden.clone()]),
        // Wave alone knows that "hidden" now has a PR. Its prLink is still null.
        page(100, None, None, 1, vec![hidden.clone()]),
        page(100, None, None, 1, vec![free.clone()]),
        // On the next refresh the issue genuinely becomes available again.
        page(100, None, None, 0, vec![]),
        page(100, None, None, 2, vec![free, hidden]),
    ]);
    let filter = unassigned();
    Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        whole_set(),
    )?;
    let tight = EngineConfig {
        listing_ttl: Duration::ZERO,
        max_requests: 1,
        ..EngineConfig::default()
    };
    let paused = Engine::new(&mut store, &source, tight).list("stellar", &filter, whole_set())?;
    assert_eq!(ids(&paused), ["free"]);
    assert!(paused.partial && !paused.total_exact);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let resumed = engine.list("stellar", &filter, whole_set())?;
    assert_eq!(ids(&resumed), ["free"]);
    assert!(!resumed.partial);
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..whole_set()
    };
    assert_eq!(ids(&engine.list("stellar", &filter, offline)?), ["free"]);
    let stale = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let again = Engine::new(&mut store, &source, stale).list("stellar", &filter, whole_set())?;
    assert_eq!(ids(&again), ["free", "hidden"]);
    let predicates: Vec<_> = source.queries().iter().map(|q| q.has_pr).collect();
    assert_eq!(
        &predicates[2..],
        &[Some(true), Some(false), Some(true), Some(false)]
    );
    source.complete();
    Ok(())
}

#[test]
fn incremental_candidates_keep_carryovers_but_not_wave_completions() -> Result<()> {
    let mut store = Store::memory()?;
    let mut carry = issue("carry", 100, false, "2025-01-01T00:00:00Z");
    carry["pendingApplicationsCount"] = json!(2);
    carry["pointsEarned"] = Value::Null;
    carry["resolvedInWave"] = Value::Null;
    let new = issue("new", 200, false, RECENT);
    let mut settled = issue("settled", 300, false, RECENT);
    settled["pointsEarned"] = json!(0);
    let mut completed = issue("completed", 300, false, RECENT);
    completed["completedAt"] = json!(RECENT);
    let mut resolved = issue("resolved", 300, false, RECENT);
    resolved["resolvedInWave"] = json!({"waveNumber": 1});
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![carry.clone()]),
        page(100, None, None, 1, vec![carry.clone()]),
        Reply::Program,
        page(100, None, None, 0, vec![]),
        // A broader incremental scan discovers a genuine addition alongside
        // GitHub-open issues that have already been completed on Wave.
        page(
            100,
            None,
            None,
            4,
            vec![completed, new.clone(), resolved, settled],
        ),
        Reply::Program,
        page(1, None, None, 2, vec![new.clone()]),
        page(100, None, None, 2, vec![new, carry]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filter = unassigned();
    let discovery = ListingOptions {
        new_since_last: true,
        ..ListingOptions::default()
    };
    let cold = engine.list("stellar", &filter, whole_set())?;
    assert_eq!(ids(&cold), ["carry"]);
    assert!(engine.list("stellar", &filter, discovery)?.data.is_empty());
    let fresh = ListingOptions {
        freshness: Freshness::Fresh,
        ..whole_set()
    };
    let incremental = engine.list("stellar", &filter, fresh)?;
    assert_eq!(ids(&incremental), ["new", "carry"]);
    assert_eq!(incremental.total, 2);
    assert!(incremental.total_exact && !incremental.partial);
    let groups = wave_core::rollup::group_by_repo(&incremental.data);
    assert_eq!((groups[0].issues, groups[0].points), (2, 300));
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        limit: 1,
        page: 2,
        ..ListingOptions::default()
    };
    let second = engine.list("stellar", &filter, offline)?;
    assert_eq!(ids(&second), ["carry"]);
    assert_eq!(second.total, 2);
    assert_eq!(ids(&engine.list("stellar", &filter, discovery)?), ["new"]);
    let full = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            full: true,
            ..fresh
        },
    )?;
    assert_eq!(ids(&full), ids(&incremental));
    assert!(!full.partial);
    let queries = source.queries();
    assert_eq!(queries[2].assigned_applicant, None);
    assert_eq!(queries[2].has_pr, Some(true));
    assert_eq!(queries[3].has_pr, Some(false));
    assert_eq!(queries[5].assigned_applicant, Some(false));
    assert_eq!(
        store.cached_issue("settled")?.unwrap().data["pointsEarned"],
        0
    );
    source.complete();
    Ok(())
}

#[test]
fn no_pr_pagination_counts_only_confirmed_candidates() -> Result<()> {
    let mut store = Store::memory()?;
    let paid = |n| {
        let mut row = issue(&format!("paid-{n}"), 1, false, RECENT);
        row["pointsEarned"] = json!(100);
        row
    };
    // Only one more match is needed, but 99 completed rows precede it.
    let mut refill: Vec<_> = (1..100).map(paid).collect();
    refill.push(issue("b", 1, false, RECENT));
    let source = Fixture::new([
        Reply::Program,
        page(
            2,
            None,
            Some("next"),
            103,
            vec![issue("a", 1, false, RECENT), paid(0)],
        ),
        page(100, Some("next"), Some("last"), 103, refill),
    ]);
    let config = EngineConfig {
        max_requests: 3,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    let filter = Filter {
        has_pr: Some(false),
        ..Filter::default()
    };
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let first = engine.list("stellar", &filter, options)?;
    assert_eq!(ids(&first), ["a"]);
    assert_eq!(first.total, 2);
    assert!(!first.total_exact && !first.partial);
    source.complete();
    Ok(())
}

#[test]
fn cached_wave_evidence_only_removes_open_availability_matches() -> Result<()> {
    let mut store = Store::memory()?;
    let mut ambiguous = issue("ambiguous", 1, false, RECENT);
    ambiguous["completedAt"] = json!("unknown");
    ambiguous["resolvedInWave"] = json!({});
    ambiguous["pointsEarned"] = json!("0");
    let mut paid = issue("paid", 1, false, RECENT);
    paid["pointsEarned"] = json!(100);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![paid.clone()]),
        page(100, None, None, 2, vec![paid, ambiguous]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let history = Filter {
        state: None,
        ..Filter::default()
    };
    let all = engine.list("stellar", &history, whole_set())?;
    assert_eq!(ids(&all), ["ambiguous", "paid"]);
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..whole_set()
    };
    for (assigned, has_pr) in [(None, Some(false)), (Some(false), None)] {
        let filter = Filter {
            assigned,
            has_pr,
            ..Filter::default()
        };
        assert_eq!(
            ids(&engine.list("stellar", &filter, offline)?),
            ["ambiguous"]
        );
    }
    let open = engine.list("stellar", &Filter::default(), offline)?;
    assert_eq!(ids(&open), ids(&all));
    source.complete();
    Ok(())
}

#[test]
fn incremental_sync_sees_issues_that_close_or_gain_a_pr() -> Result<()> {
    let mut store = Store::memory()?;
    let closing = issue("closing", 300, false, RECENT);
    let gaining_pr = issue("gaining-pr", 200, false, RECENT);
    let staying = issue("staying", 100, false, RECENT);
    let mut closed = issue("closing", 300, false, "2026-11-24T16:05:00Z");
    closed["state"] = json!("closed");
    let with_pr = issue("gaining-pr", 200, true, "2026-11-24T16:05:00Z");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 3, vec![closing.clone()]),
        page(
            100,
            None,
            None,
            3,
            vec![closing, gaining_pr, staying.clone()],
        ),
        page(100, None, None, 1, vec![with_pr]),
        page(100, None, None, 2, vec![closed, staying]),
    ]);
    let config = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    let first = engine.list("stellar", &unassigned(), whole_set())?;
    assert_eq!(ids(&first), ["closing", "gaining-pr", "staying"]);
    let second = engine.list("stellar", &unassigned(), whole_set())?;
    assert!(!second.partial);
    assert_eq!(ids(&second), ["staying"]);
    let pushed: Vec<_> = source
        .queries()
        .iter()
        .map(|query| (query.state.clone(), query.has_pr))
        .collect();
    // Both incremental partitions include changes of state.
    let narrow = (Some("open".to_owned()), Some(false));
    assert_eq!(
        pushed,
        [
            narrow.clone(),
            narrow,
            (None, Some(true)),
            (None, Some(false))
        ]
    );
    source.complete();
    Ok(())
}

#[test]
fn warm_open_scope_serves_unassigned_queries_without_requests() -> Result<()> {
    let mut store = Store::memory()?;
    let mut wave_assigned = issue("wave-assigned", 500, false, RECENT);
    wave_assigned["assignedApplicant"] = json!({"id": "applicant"});
    let mut github_assigned = issue("github-assigned", 400, false, RECENT);
    github_assigned["assignees"] = json!([{"login": "someone"}]);
    let rows = vec![
        wave_assigned,
        github_assigned,
        issue("free", 300, false, RECENT),
        issue("small", 10, false, RECENT),
    ];
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 4, rows[..1].to_vec()),
        page(100, None, None, 4, rows),
    ]);
    let options = ListingOptions {
        sort: Sort::Points,
        ..ListingOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let warm = engine.list("stellar", &Filter::default(), options)?;
    assert_eq!(warm.total, 4);
    assert_eq!(warm.plan.remote.assigned_applicant, None);

    let high_value = Filter {
        assigned: Some(false),
        points: Some(Bounds {
            min: Some(200),
            max: None,
        }),
        ..Filter::default()
    };
    let result = engine.list("stellar", &high_value, options)?;
    assert!(!result.partial);
    assert_eq!(ids(&result), ["free"]);
    assert_eq!(result.as_of, warm.as_of);
    assert_eq!(result.plan.remote.assigned_applicant, None);
    // The program and the warm scope's probe plus single page only.
    assert_eq!(source.queries().len(), 2);
    source.complete();
    Ok(())
}

#[test]
fn discovery_pages_preserve_unread_matches_without_resending_delivered_rows() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 1, false, RECENT);
    let b = issue("b", 2, false, RECENT);
    let c = issue("c", 3, false, RECENT);
    let d = issue("d", 4, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![a.clone()]),
        page(100, None, None, 1, vec![a.clone()]),
        Reply::Program,
        page(100, None, None, 4, vec![a, b, c, d]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filter = Filter::default();
    let mut options = ListingOptions {
        new_since_last: true,
        sort: Sort::Points,
        limit: 1,
        ..ListingOptions::default()
    };
    let baseline = engine.list("stellar", &filter, options)?;
    assert_eq!(baseline.total, 0);
    assert!(!baseline.partial);
    options.freshness = Freshness::Fresh;
    let report = engine.list("stellar", &filter, options)?;
    assert_eq!(report.total, 3);
    assert_eq!(ids(&report), ["d"]);
    options.freshness = Freshness::Default;
    options.page = 2;
    assert_eq!(ids(&engine.list("stellar", &filter, options)?), ["c"]);
    assert!(engine.list("stellar", &filter, options)?.data.is_empty());
    options.page = 3;
    assert_eq!(ids(&engine.list("stellar", &filter, options)?), ["b"]);
    options.page = 1;
    assert_eq!(engine.list("stellar", &filter, options)?.total, 0);
    source.complete();
    Ok(())
}

#[test]
fn github_reference_resolves_via_title_but_requires_exact_repo_and_number() -> Result<()> {
    const ID: &str = "76031d64-bd10-4ced-a700-79b271796be9";
    let mut store = Store::memory()?;
    let expected = issue(ID, 9, false, RECENT);
    let mut wrong_repo = issue("another-repo", 10, false, RECENT);
    wrong_repo["repo"]["gitHubRepoFullName"] = json!("other/repo");
    let mut wrong_number = issue("another-number", 10, false, RECENT);
    wrong_number["gitHubIssueNumber"] = json!(6);
    let source = Fixture::new([
        Reply::Program,
        Reply::Title("title discovered from GitHub".into()),
        Reply::Listing {
            limit: 20,
            cursor: None,
            search: Some("title discovered from GitHub"),
            page: Page {
                data: vec![wrong_repo, wrong_number, expected.clone()],
                total: Some(3),
                next_cursor: None,
            },
        },
        Reply::Issue(None),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let offline = engine.issue("owner/repo#7", Freshness::Offline, "stellar")?;
    assert!(offline.data.is_none());
    assert!(offline.partial);
    let result = engine.issue(
        "https://github.com/OWNER/repo/issues/7?ignored#anchor",
        Freshness::Default,
        "stellar",
    )?;
    assert_eq!(result.data, Some(expected.clone()));
    assert_eq!(
        engine
            .issue("owner/repo#7", Freshness::Default, "stellar")?
            .data,
        Some(expected)
    );
    let missing = engine.issue(ID, Freshness::Fresh, "stellar")?;
    assert!(missing.data.is_none());
    assert!(!missing.partial);
    assert!(!engine.issue(ID, Freshness::Default, "stellar")?.partial);
    source.complete();
    Ok(())
}

#[test]
fn offline_cold_and_stale_queries_expose_partial_and_as_of() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(20, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let config = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    let filters = Filter::default();
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..ListingOptions::default()
    };
    let cold = engine.list("stellar", &filters, offline)?;
    assert!(cold.partial);
    assert!(cold.as_of.is_none());
    let fetched = engine.list("stellar", &filters, ListingOptions::default())?;
    let stale = engine.list("stellar", &filters, offline)?;
    assert!(!stale.partial);
    assert!(stale
        .warnings
        .iter()
        .any(|warning| warning.contains("stale")));
    assert_eq!(stale.as_of, fetched.as_of);
    assert_eq!(ids(&stale), ["a"]);
    source.complete();
    assert_eq!(store.prune(Utc::now() + TimeDelta::days(1))?.issues, 1);
    Ok(())
}

#[test]
fn offline_local_filters_can_use_a_complete_broader_listing() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            20,
            None,
            None,
            3,
            vec![
                issue("a", 4, false, RECENT),
                issue("b", 2, false, RECENT),
                issue("has-pr", 9, true, RECENT),
            ],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let cached = engine.list("stellar", &Filter::default(), ListingOptions::default())?;
    let filters = Filter {
        has_pr: Some(false),
        points: Some(Bounds {
            min: Some(2),
            max: None,
        }),
        ..Filter::default()
    };
    let options = ListingOptions {
        freshness: Freshness::Offline,
        sort: Sort::Points,
        ..ListingOptions::default()
    };
    let result = engine.list("stellar", &filters, options)?;
    assert!(result.partial && !result.total_exact);
    assert_eq!(result.as_of, cached.as_of);
    assert_eq!(result.total, 2);
    assert_eq!(ids(&result), ["a", "b"]);

    let needs_history = Filter {
        never_applied: Some(true),
        ..filters
    };
    let unsupported = engine.list("stellar", &needs_history, options)?;
    assert!(unsupported.partial);
    assert!(unsupported.data.is_empty());
    source.complete();
    Ok(())
}

#[test]
fn offline_local_filters_report_compatible_cached_prefix_as_partial() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            1,
            None,
            Some("next"),
            200,
            vec![issue("a", 4, false, RECENT)],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let cached = engine.list("stellar", &Filter::default(), options)?;
    let result = engine.list(
        "stellar",
        &Filter {
            has_pr: Some(false),
            ..Filter::default()
        },
        ListingOptions {
            freshness: Freshness::Offline,
            ..options
        },
    )?;
    assert!(result.partial);
    assert_eq!(result.as_of, cached.as_of);
    assert_eq!(result.total, 1);
    assert_eq!(ids(&result), ["a"]);
    source.complete();
    Ok(())
}

#[test]
fn cached_github_references_use_the_selected_program_and_keep_tombstones() -> Result<()> {
    const FIRST: &str = "810bd280-8b08-42ac-ac02-b1ba84031b5b";
    const SECOND: &str = "9cbec4aa-4976-474b-b682-3f6a13db499b";
    let mut store = Store::memory()?;
    let first = issue(FIRST, 10, false, RECENT);
    let mut second = issue(SECOND, 10, false, RECENT);
    second["waveProgramId"] = json!("second-program");
    // A UUID Wave no longer has is not the last word: each online lookup
    // then searches the program, which here proves the issue absent.
    let lookup = || {
        [
            Reply::Title("Issue title".into()),
            Reply::Listing {
                limit: 20,
                cursor: None,
                search: Some("Issue title"),
                page: Page {
                    data: Vec::new(),
                    total: Some(0),
                    next_cursor: None,
                },
            },
            page(100, None, None, 0, Vec::new()),
        ]
    };
    let source = Fixture::new(
        [
            Reply::Program,
            Reply::ProgramRef("second", "second-program"),
            Reply::Issue(None),
            // --fresh refreshes the program record too.
            Reply::Program,
        ]
        .into_iter()
        .chain(lookup())
        .chain(lookup()),
    );
    let now = Utc::now();
    store.upsert_issue(&first, now - TimeDelta::seconds(5))?;
    store.upsert_issue(&second, now)?;
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.program("stellar", Freshness::Default)?;
    engine.program("second", Freshness::Default)?;
    assert_eq!(
        engine
            .issue("owner/repo#7", Freshness::Offline, "stellar")?
            .data,
        Some(first)
    );
    assert_eq!(
        engine
            .issue("owner/repo#7", Freshness::Offline, "second")?
            .data,
        Some(second.clone())
    );
    assert!(engine
        .issue("owner/repo#7", Freshness::Fresh, "stellar")?
        .data
        .is_none());
    let gone = engine.issue("owner/repo#7", Freshness::Default, "stellar")?;
    assert!(gone.data.is_none());
    assert!(!gone.partial);
    assert_eq!(
        engine
            .issue("owner/repo#7", Freshness::Default, "second")?
            .data,
        Some(second)
    );
    source.complete();
    Ok(())
}

#[test]
fn learning_repo_id_does_not_restart_an_unfinished_scope() -> Result<()> {
    let mut store = Store::memory()?;
    let mut matching = issue("a", 1, false, RECENT);
    matching["repo"]["id"] = json!("1d9c0e08-0a2d-477f-bafd-89e389039fc9");
    let mut other = issue("b", 2, false, RECENT);
    other["repo"]["gitHubRepoFullName"] = json!("another/repo");
    // The gateway budget runs out on the repository lookup, so the first run
    // falls back to the program-wide scope and learns the UUID from an issue.
    let source = Fixture::new([
        Reply::Program,
        Reply::RepoBudget,
        page(1, None, None, 100, vec![matching.clone()]),
        page(100, None, Some("continue-broad"), 101, vec![matching]),
        page(100, Some("continue-broad"), None, 2, vec![other]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let options = ListingOptions::default();
    let config = EngineConfig {
        max_requests: 4,
        ..EngineConfig::default()
    };
    let partial =
        Engine::new(&mut store, &source, config.clone()).list("stellar", &filter, options)?;
    assert!(partial.partial);
    assert!(partial
        .warnings
        .iter()
        .any(|warning| warning.contains("before resolving repository")));
    assert_eq!(partial.plan.remote.repo_id, None);
    let mut engine = Engine::new(&mut store, &source, config);
    let resumed = engine.list("stellar", &filter, options)?;
    assert!(!resumed.partial);
    assert_eq!(ids(&resumed), ["a"]);
    assert_eq!(ids(&engine.list("stellar", &filter, options)?), ["a"]);
    source.complete();
    Ok(())
}

const REPO_UUID: &str = "34cd190c-38d7-4de6-bc24-66a5682bc07c";

fn repo_record(name: &str, id: &str, issues: u64, stars: u64) -> Value {
    json!({
        "id": format!("program-repo-{id}"),
        "waveProgramId": PROGRAM,
        "status": "approved",
        "issueCount": issues,
        "pointsRemaining": 1000,
        "repo": {
            "id": id,
            "gitHubRepoFullName": name,
            "languages": {"Rust": 10},
            "stargazersCount": stars,
        },
    })
}

fn repos_reply(
    search: Option<&'static str>,
    page_number: u32,
    limit: u32,
    has_next: bool,
    data: Vec<Value>,
) -> Reply {
    Reply::Repos {
        search,
        page_number,
        limit,
        page: Page {
            total: Some(data.len() as u64),
            data,
            next_cursor: has_next.then(|| (page_number + 1).to_string()),
        },
    }
}

fn repo_issue(id: &str, points: u32) -> Value {
    let mut value = issue(id, points, false, RECENT);
    value["repo"]["id"] = json!(REPO_UUID);
    value
}

#[test]
fn repo_shortlist_uses_a_newer_complete_program_sync_and_preserves_discovery() -> Result<()> {
    let mut store = Store::memory()?;
    let row = repo_issue("new", 200);
    let other = available_issue("other", "org/other", Some("other-id"), 400);
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 0, 0)],
        ),
        page(1, None, None, 0, vec![]),
        page(1, None, None, 2, vec![other.clone()]),
        page(100, None, None, 2, vec![other, row]),
        // --fresh still refreshes the repository itself.
        Reply::Program,
        page(100, None, None, 0, vec![]),
        page(100, None, None, 1, vec![repo_issue("later", 150)]),
    ]);
    let repo = Filter {
        repos: vec![REPO.into()],
        ..unassigned()
    };
    let discovery = ListingOptions {
        new_since_last: true,
        ..ListingOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let empty = engine.list("stellar", &repo, discovery)?;
    assert!(empty.data.is_empty());
    let broad = engine.list("stellar", &unassigned(), whole_set())?;
    assert!(broad.as_of > empty.as_of);
    for freshness in [Freshness::Default, Freshness::Offline] {
        let options = ListingOptions {
            freshness,
            ..whole_set()
        };
        let plan = engine.explain("stellar", &repo, options)?;
        let listing = engine.list("stellar", &repo, options)?;
        assert_eq!(ids(&listing), ["new"]);
        assert_eq!(listing.as_of, broad.as_of);
        assert!(listing.total_exact && !listing.partial);
        assert_eq!(plan.remote, listing.plan.remote);
        assert_eq!(plan.next_sync, Some(NextSync::Cached));
        assert_eq!(plan.next_run.unwrap().requests, Some(0));
    }
    assert_eq!(ids(&engine.list("stellar", &repo, discovery)?), ["new"]);
    assert!(engine.list("stellar", &repo, discovery)?.data.is_empty());

    let fresh = ListingOptions {
        freshness: Freshness::Fresh,
        ..whole_set()
    };
    assert_eq!(
        engine.explain("stellar", &repo, fresh)?.next_sync,
        Some(NextSync::Incremental)
    );
    let updated = engine.list("stellar", &repo, fresh)?;
    assert_eq!(ids(&updated), ["later"]);
    assert_eq!(
        source.queries().last().unwrap().repo_id.as_deref(),
        Some(REPO_UUID)
    );
    let reread = engine.list("stellar", &repo, whole_set())?;
    assert_eq!(reread.as_of, updated.as_of);
    assert_eq!(ids(&reread), ["later"]);
    source.complete();
    Ok(())
}

#[test]
fn repo_shortlist_keeps_no_pr_membership_over_a_wider_program_sync() -> Result<()> {
    let paged = ListingOptions::default();
    for (seed, options) in [
        (paged, paged),
        (whole_set(), whole_set()),
        (whole_set(), paged),
    ] {
        let mut store = Store::memory()?;
        let taken = repo_issue("hidden-pr", 400);
        let mut closed = repo_issue("closed", 400);
        closed["state"] = json!("closed");
        let row = repo_issue("open", 100);
        let source = Fixture::new([
            Reply::Program,
            repos_reply(
                Some(REPO),
                1,
                100,
                false,
                vec![repo_record(REPO, REPO_UUID, 0, 0)],
            ),
            page(if seed.all { 1 } else { 21 }, None, None, 0, vec![]),
            page(1, None, None, 3, vec![row.clone()]),
            page(100, None, None, 3, vec![row, taken, closed]),
        ]);
        let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
        let repo = Filter {
            repos: vec![REPO.into()],
            has_pr: Some(false),
            ..Filter::default()
        };
        let exact = engine.list("stellar", &repo, seed)?;
        assert!(exact.data.is_empty());
        let all_states = Filter {
            state: None,
            ..Filter::default()
        };
        let broad = engine.list("stellar", &all_states, whole_set())?;
        assert_eq!(broad.total, 3);
        for freshness in [Freshness::Default, Freshness::Offline] {
            let options = ListingOptions {
                freshness,
                ..options
            };
            let result = engine.list("stellar", &repo, options)?;
            assert_eq!(ids(&result), ids(&exact));
            assert_eq!(result.as_of, exact.as_of);
            assert!(result.total_exact && !result.partial);
            let plan = engine.explain("stellar", &repo, options)?;
            assert_eq!(plan.remote, exact.plan.remote);
            assert_eq!(plan.next_sync, Some(NextSync::Cached));
        }
        source.complete();
    }
    Ok(())
}

#[test]
fn repo_shortlist_keeps_exact_membership_until_the_newer_program_sync_finishes() -> Result<()> {
    let mut store = Store::memory()?;
    let old = repo_issue("old", 100);
    let free = repo_issue("shared", 200);
    let mut taken = free.clone();
    taken["assignees"] = json!([{"login": "contributor"}]);
    let other = available_issue("other", "org/other", Some("other-id"), 400);
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 1, 0)],
        ),
        page(1, None, None, 2, vec![old.clone()]),
        page(100, None, None, 2, vec![old.clone(), free]),
        page(1, None, None, 2, vec![taken.clone()]),
        page(100, None, Some("next"), 2, vec![taken]),
        page(100, Some("next"), None, 2, vec![other]),
        page(1, None, None, 1, vec![old.clone()]),
        page(100, None, None, 1, vec![old]),
    ]);
    let repo = Filter {
        repos: vec![REPO.into()],
        search: Some("test".into()),
        ..unassigned()
    };
    let exact = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &repo,
        whole_set(),
    )?;
    assert_eq!(ids(&exact), ["old", "shared"]);
    let paused = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 2,
            ..EngineConfig::default()
        },
    )
    .list("stellar", &unassigned(), whole_set())?;
    assert!(paused.partial);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..whole_set()
    };
    for options in [whole_set(), offline] {
        let cached = engine.list("stellar", &repo, options)?;
        // The unfinished sync cannot replace exact membership, but the
        // shared issue now has a GitHub assignee and must be filtered out.
        assert_eq!(ids(&cached), ["old"]);
        assert_eq!(cached.as_of, exact.as_of);
        assert!(cached.total_exact && !cached.partial);
    }
    let completed = engine.list("stellar", &unassigned(), whole_set())?;
    for options in [whole_set(), offline] {
        let cached = engine.list("stellar", &repo, options)?;
        assert!(cached.data.is_empty());
        assert_eq!(cached.as_of, completed.as_of);
        assert!(cached.total_exact && !cached.partial);
    }
    let full = ListingOptions {
        full: true,
        ..whole_set()
    };
    assert_eq!(
        engine.explain("stellar", &repo, full)?.next_sync,
        Some(NextSync::Full)
    );
    let replacement = engine.list("stellar", &repo, full)?;
    assert_eq!(ids(&replacement), ["old"]);
    assert_eq!(replacement.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(
        engine.list("stellar", &repo, offline)?.as_of,
        replacement.as_of
    );
    source.complete();
    Ok(())
}

#[test]
fn cold_repo_filter_resolves_its_uuid_once_and_pushes_repo_id() -> Result<()> {
    let mut store = Store::memory()?;
    // Wave's fuzzy search also returns repositories with similar names.
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some("Owner/Repo"),
            1,
            100,
            false,
            vec![
                repo_record("owner/repo-extra", "similar-id", 50, 0),
                repo_record("other/owner-repo", "other-id", 40, 0),
                repo_record("OWNER/REPO", REPO_UUID, 3, 0),
            ],
        ),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
        page(1, None, None, 1, vec![repo_issue("a", 5)]),
        page(100, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec!["Owner/Repo".into()],
        ..Filter::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let first = engine.list("stellar", &filter, ListingOptions::default())?;
    assert_eq!(first.plan.mode, Mode::Passthrough);
    assert_eq!(first.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(ids(&first), ["a"]);
    assert!(!first.partial);

    // A later scoped preset reuses the stored UUID without another lookup.
    let high_value = Filter {
        points: Some(Bounds {
            min: Some(1),
            max: None,
        }),
        ..filter.clone()
    };
    let scoped = engine.list("stellar", &high_value, ListingOptions::default())?;
    assert_eq!(scoped.plan.mode, Mode::ScopedSync);
    assert_eq!(scoped.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(ids(&scoped), ["a"]);
    assert_eq!(source.repo_ids(), vec![Some(REPO_UUID.to_owned()); 3]);
    source.complete();
    Ok(())
}

#[test]
fn repo_lookup_continues_to_later_search_pages() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            true,
            vec![repo_record("owner/repository", "similar-id", 9, 0)],
        ),
        repos_reply(
            Some(REPO),
            2,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 1, 0)],
        ),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    source.complete();
    Ok(())
}

#[test]
fn failed_repo_lookup_falls_back_to_the_program_wide_scope() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        Reply::RepoError,
        page(1, None, None, 1, vec![issue("a", 1, false, RECENT)]),
        page(100, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id, None);
    assert_eq!(ids(&listing), ["a"]);
    assert!(listing
        .warnings
        .iter()
        .any(|warning| warning.contains("could not resolve repository owner/repo")));
    source.complete();
    Ok(())
}

#[test]
fn repo_listed_without_a_uuid_falls_back_to_local_filtering() -> Result<()> {
    let mut store = Store::memory()?;
    let mut record = repo_record(REPO, REPO_UUID, 1, 0);
    record["repo"]
        .as_object_mut()
        .expect("repo object")
        .remove("id");
    let source = Fixture::new([
        Reply::Program,
        repos_reply(Some(REPO), 1, 100, false, vec![record]),
        page(1, None, None, 1, vec![issue("a", 1, false, RECENT)]),
        page(100, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id, None);
    assert_eq!(ids(&listing), ["a"]);
    assert!(listing
        .warnings
        .iter()
        .any(|warning| warning.contains("listed repository owner/repo without its UUID")));
    source.complete();
    Ok(())
}

#[test]
fn an_over_budget_fallback_says_why_the_repository_is_listed_program_wide() -> Result<()> {
    let mut store = Store::memory()?;
    let mut record = repo_record(REPO, REPO_UUID, 1, 0);
    record["repo"]["id"] = Value::Null;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(Some(REPO), 1, 100, false, vec![record]),
        page(1, None, None, 9_000, vec![issue("a", 1, false, RECENT)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let error = Engine::new(&mut store, &source, EngineConfig::default())
        .list("stellar", &filter, ListingOptions::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("Wave listed repository owner/repo without its UUID"),
        "{error}"
    );
    assert!(error.contains("90 page requests"), "{error}");
    assert!(!error.contains("narrow with --repo"), "{error}");
    source.complete();
    Ok(())
}

#[test]
fn tight_budget_skips_the_repo_lookup_to_keep_the_listing_affordable() -> Result<()> {
    let mut store = Store::memory()?;
    // The program fetch leaves two requests: enough for the probe and one page,
    // not for a repository search as well.
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![issue("a", 1, false, RECENT)]),
        page(100, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let config = EngineConfig {
        max_requests: 3,
        ..EngineConfig::default()
    };
    let listing = Engine::new(&mut store, &source, config).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id, None);
    assert_eq!(ids(&listing), ["a"]);
    assert!(listing.warnings.iter().any(
        |warning| warning.contains("request budget too small to resolve repository owner/repo")
    ));
    source.complete();
    Ok(())
}

#[test]
fn repo_lookup_stops_paging_before_it_spends_the_listing_budget() -> Result<()> {
    let mut store = Store::memory()?;
    // The program fetch leaves three requests: one search page, then the
    // probe and one listing page. A second search page would starve the listing.
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            true,
            vec![repo_record("owner/repository", "similar-id", 9, 0)],
        ),
        page(1, None, None, 1, vec![issue("a", 1, false, RECENT)]),
        page(100, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let config = EngineConfig {
        max_requests: 4,
        ..EngineConfig::default()
    };
    let listing = Engine::new(&mut store, &source, config).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id, None);
    assert_eq!(ids(&listing), ["a"]);
    assert!(listing.warnings.iter().any(
        |warning| warning.contains("request budget too small to resolve repository owner/repo")
    ));
    source.complete();
    Ok(())
}

/// A page of Wave's issue search for `search`.
fn search_page(search: &'static str, total: u64, data: Vec<Value>) -> Reply {
    Reply::Listing {
        limit: 100,
        cursor: None,
        search: Some(search),
        page: Page {
            data,
            total: Some(total),
            next_cursor: None,
        },
    }
}

fn other_repo_issue(id: &str) -> Value {
    let mut value = issue(id, 1, false, RECENT);
    value["repo"] = json!({"id": "other-id", "gitHubRepoFullName": "owner/other"});
    value
}

#[test]
fn repo_outside_a_complete_cached_catalogue_is_a_clear_error() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            None,
            1,
            1,
            false,
            vec![repo_record("owner/missing-fork", "similar-id", 2, 0)],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.ranked_repos("stellar", &RepoOptions::default())?;
    let filter = Filter {
        repos: vec!["owner/missing".into()],
        ..Filter::default()
    };
    // The complete catalogue settles it without another request.
    let error = engine
        .list("stellar", &filter, ListingOptions::default())
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "repository owner/missing is not in the Wave program stellar; find repositories with: dwave repos --search missing"
    );
    source.complete();
    Ok(())
}

#[test]
fn a_repo_search_miss_is_not_proof_the_repo_is_outside_the_program() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some("owner/missing"),
            1,
            100,
            false,
            vec![repo_record("owner/missing-fork", "similar-id", 2, 0)],
        ),
        search_page("missing", 1, vec![other_repo_issue("x")]),
        page(100, None, Some("next"), 2, vec![other_repo_issue("y")]),
    ]);
    let filter = Filter {
        repos: vec!["owner/missing".into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert!(listing.data.is_empty());
    assert!(listing.partial);
    assert!(!listing.total_exact);
    assert_eq!(listing.plan.remote.repo_id, None);
    assert_eq!(
        listing.warnings,
        ["could not resolve repository owner/missing in the Wave program stellar: Wave's repository search did not list it, and a Wave issue search for missing did not list any of its issues, and the first page of the program's Wave issues did not list any of its issues; it was not listed, since only its UUID narrows the listing to it. Record its UUID with `dwave issue show owner/missing#N` (N: one of its issue numbers) or `dwave repos --program stellar` (reads the whole repository catalogue), then rerun"]
    );
    source.complete();
    Ok(())
}

#[test]
fn a_repo_the_search_misses_resolves_through_its_wave_issues() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(Some(REPO), 1, 100, false, vec![]),
        // Wave matches the name in issue text; only an exact repository counts.
        search_page("repo", 2, vec![other_repo_issue("x"), repo_issue("a", 5)]),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let listing = engine.list("stellar", &filter, ListingOptions::default())?;
    assert_eq!(listing.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(ids(&listing), ["a"]);
    assert!(!listing.partial);
    assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);
    assert_eq!(source.repo_ids(), [None, Some(REPO_UUID.to_owned())]);
    // The UUID is cached: the next run needs no lookup.
    let again = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            freshness: Freshness::Offline,
            ..ListingOptions::default()
        },
    )?;
    assert_eq!(ids(&again), ["a"]);
    source.complete();
    Ok(())
}

#[test]
fn a_repo_found_on_the_programs_first_issue_page_resolves() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(Some(REPO), 1, 100, false, vec![]),
        search_page("repo", 0, vec![]),
        page(100, None, Some("next"), 300, vec![repo_issue("a", 5)]),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(ids(&listing), ["a"]);
    source.complete();
    Ok(())
}

/// Runs whose cached repository UUIDs are always due for a recheck.
fn recheck_config() -> EngineConfig {
    EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    }
}

#[test]
fn an_empty_listing_under_a_stale_repo_uuid_relists_under_the_current_one() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, "stale-id", 1, 0)],
        ),
        page(20, None, None, 0, vec![]),
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 1, 0)],
        ),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, recheck_config()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(listing.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(ids(&listing), ["a"]);
    assert!(listing.warnings.iter().any(|warning| warning
        == "the cached Wave UUID of repository owner/repo was stale; listed it under its current UUID"));
    assert_eq!(
        source.repo_ids(),
        [Some("stale-id".to_owned()), Some(REPO_UUID.to_owned())]
    );
    source.complete();
    Ok(())
}

#[test]
fn an_empty_listing_under_a_confirmed_repo_uuid_stays_exact() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 0, 0)],
        ),
        page(20, None, None, 0, vec![]),
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 0, 0)],
        ),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, recheck_config()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert!(listing.data.is_empty());
    assert!(listing.total_exact);
    assert!(!listing.partial);
    assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);
    source.complete();
    Ok(())
}

#[test]
fn an_empty_listing_under_an_unconfirmed_repo_uuid_is_partial() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, "stale-id", 1, 0)],
        ),
        page(20, None, None, 0, vec![]),
        repos_reply(Some(REPO), 1, 100, false, vec![]),
        search_page("repo", 0, vec![]),
        page(100, None, None, 1, vec![other_repo_issue("x")]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = Engine::new(&mut store, &source, recheck_config()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert!(listing.data.is_empty());
    assert!(listing.partial);
    assert!(!listing.total_exact);
    assert!(listing.warnings.iter().any(|warning| warning.starts_with(
        "the listing under repository owner/repo's cached Wave UUID held none of its issues, and the UUID could not be rechecked: Wave's repository search did not list it"
    )));
    source.complete();
    Ok(())
}

#[test]
fn offline_explain_and_multi_repo_filters_do_not_resolve_remotely() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![issue("a", 1, false, RECENT)]),
        page(100, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let single = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let explain = engine.explain("stellar", &single, ListingOptions::default())?;
    assert_eq!(explain.remote.repo_id, None);
    // Offline, `--explain` measures nothing: no program, lookup, or probe.
    let (offline, warnings) = engine.explain_measured(
        "stellar",
        &single,
        ListingOptions {
            freshness: Freshness::Offline,
            ..whole_set()
        },
    )?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(offline.measured, None);
    assert_eq!(offline.estimated_requests, None);
    assert_eq!(offline.estimate_basis, None);
    assert_eq!(offline.next_sync, Some(NextSync::Cached));
    let next = offline.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(0), Bound::Exact));
    assert!(source.queries().is_empty());

    // Different repositories keep the program-wide scope with a local OR filter.
    let several = Filter {
        repos: vec![REPO.into(), "another/repo".into()],
        ..Filter::default()
    };
    let listing = engine.list("stellar", &several, ListingOptions::default())?;
    assert_eq!(listing.plan.remote.repo_id, None);
    assert_eq!(ids(&listing), ["a"]);

    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..ListingOptions::default()
    };
    let cached = engine.list("stellar", &single, offline)?;
    assert_eq!(cached.plan.remote.repo_id, None);
    assert_eq!(ids(&cached), ["a"]);
    source.complete();
    Ok(())
}

fn catalogue_page(
    search: Option<&'static str>,
    page_number: u32,
    total: u64,
    has_next: bool,
    data: Vec<Value>,
) -> Reply {
    Reply::Repos {
        search,
        page_number,
        limit: 100,
        page: Page {
            data,
            total: Some(total),
            next_cursor: has_next.then(|| (page_number + 1).to_string()),
        },
    }
}

fn repo_names(listing: &RepoListing) -> Vec<&str> {
    listing
        .data
        .iter()
        .map(|record| record["repo"]["gitHubRepoFullName"].as_str().unwrap())
        .collect()
}

fn ranked_by(sort: RepoOrder) -> RepoOptions {
    RepoOptions {
        sort: Some(sort),
        ..RepoOptions::default()
    }
}

const SYNC_AVAILABLE: &str = "dwave sync --unassigned --no-pr --program stellar";

#[test]
fn a_complete_empty_repo_catalogue_needs_no_issue_sync() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(Some("no-match"), 1, 0, false, vec![]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let options = RepoOptions {
        search: Some("no-match".into()),
        ..ranked_by(RepoOrder::Weighted)
    };
    let online = engine.ranked_repos("stellar", &options)?;
    let offline = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            sort: Some(RepoOrder::Available),
            ..options
        },
    )?;
    for listing in [online, offline] {
        assert!(listing.data.is_empty());
        assert_eq!(listing.total, 0);
        // Wave's fuzzy search misses repositories: an empty answer is no
        // exact zero.
        assert!(!listing.total_exact);
        assert!(!listing.partial);
        assert_eq!(
            listing.warnings,
            ["Wave's repository search listed nothing for \"no-match\", but it misses some repositories in the program; check one by name with: dwave issues --program stellar --repo OWNER/REPO"]
        );
    }
    assert!(source.queries().is_empty());
    source.complete();
    Ok(())
}

#[test]
fn a_single_repo_catalogue_syncs_just_that_repo_and_uses_its_id() -> Result<()> {
    let mut store = Store::memory()?;
    // The cached issue can retain a former repository name.
    let issue = available_issue("a", "owner/old", Some(REPO_UUID), 100);
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            Some("exact"),
            1,
            1,
            false,
            vec![repo_record(REPO, REPO_UUID, 9, 0)],
        ),
        page(1, None, None, 1, vec![issue.clone()]),
        page(100, None, None, 1, vec![issue]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let options = RepoOptions {
        search: Some("exact".into()),
        ..ranked_by(RepoOrder::Weighted)
    };
    let online = engine.ranked_repos("stellar", &options)?;
    let offline = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            sort: Some(RepoOrder::Issues),
            ..options
        },
    )?;
    for listing in [online, offline] {
        assert_eq!(repo_names(&listing), [REPO]);
        assert_eq!(listing.data[0][AVAILABLE_FIELD]["weighted_points"], 400);
        assert!(!listing.partial);
        assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);
    }
    assert_eq!(
        source.repo_ids(),
        [Some(REPO_UUID.into()), Some(REPO_UUID.into())]
    );
    source.complete();
    Ok(())
}

#[test]
fn a_single_repo_catalogue_reuses_complete_but_not_unfinished_program_syncs() -> Result<()> {
    for complete in [true, false] {
        let mut store = Store::memory()?;
        let issue = available_issue("a", REPO, Some(REPO_UUID), 100);
        let replies = [
            Reply::Program,
            page(1, None, None, 1, vec![issue.clone()]),
            page(
                100,
                None,
                (!complete).then_some("global-page-2"),
                1,
                vec![issue.clone()],
            ),
            catalogue_page(
                Some("exact"),
                1,
                1,
                false,
                vec![repo_record(REPO, REPO_UUID, 9, 0)],
            ),
        ];
        let narrow = [
            page(1, None, None, 1, vec![issue.clone()]),
            page(100, None, None, 1, vec![issue]),
        ];
        let source = Fixture::new(
            replies
                .into_iter()
                .chain(narrow.into_iter().filter(|_| !complete)),
        );
        let list = Engine::new(
            &mut store,
            &source,
            EngineConfig {
                max_requests: 3,
                ..EngineConfig::default()
            },
        )
        .list("stellar", &available_filter(), whole_set())?;
        assert_eq!(list.partial, !complete);

        let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
        let listing = engine.ranked_repos(
            "stellar",
            &RepoOptions {
                search: Some("exact".into()),
                ..ranked_by(RepoOrder::Weighted)
            },
        )?;
        assert_eq!(listing.data[0][AVAILABLE_FIELD]["weighted_points"], 400);
        assert!(!listing.partial);
        let expected = if complete {
            vec![None, None]
        } else {
            vec![None, None, Some(REPO_UUID.into()), Some(REPO_UUID.into())]
        };
        assert_eq!(source.repo_ids(), expected);
        source.complete();
    }
    Ok(())
}

#[test]
fn single_repo_ranking_prefers_a_newer_complete_program_snapshot_to_a_paused_refresh() -> Result<()>
{
    for visible in [true, false] {
        let mut store = Store::memory()?;
        let old = available_issue("old", REPO, Some(REPO_UUID), 100);
        let new = available_issue("new", REPO, Some(REPO_UUID), 200);
        let other = available_issue("other", "other/repo", Some("other-id"), 500);
        let interrupted = if visible {
            page(100, None, Some("repo-page-2"), 1, vec![old.clone()])
        } else {
            Reply::BeforeListing(Box::new(|| Err(BudgetExhausted.into())))
        };
        let source = Fixture::new([
            Reply::Program,
            catalogue_page(
                Some("exact"),
                1,
                1,
                false,
                vec![repo_record(REPO, REPO_UUID, 9, 0)],
            ),
            page(1, None, None, 1, vec![old]),
            interrupted,
            page(1, None, None, 2, vec![new.clone()]),
            page(100, None, Some("global-page-2"), 2, vec![new]),
            page(100, Some("global-page-2"), None, 2, vec![other]),
        ]);
        let options = RepoOptions {
            search: Some("exact".into()),
            ..ranked_by(RepoOrder::Weighted)
        };
        let first = Engine::new(
            &mut store,
            &source,
            EngineConfig {
                max_requests: 4,
                ..EngineConfig::default()
            },
        )
        .ranked_repos("stellar", &options)?;
        assert!(first.partial);
        assert!(first.data[0][AVAILABLE_FIELD].is_null());

        let pending = Engine::new(
            &mut store,
            &source,
            EngineConfig {
                max_requests: 2,
                ..EngineConfig::default()
            },
        )
        .list("stellar", &available_filter(), whole_set())?;
        assert!(pending.partial);
        let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
        let offline = engine.ranked_repos(
            "stellar",
            &RepoOptions {
                freshness: Freshness::Offline,
                ..options.clone()
            },
        )?;
        assert!(offline.partial);
        assert!(offline.data[0][AVAILABLE_FIELD].is_null());
        assert!(!offline
            .warnings
            .iter()
            .any(|warning| warning.contains("broader listing")));
        let complete = engine.list("stellar", &available_filter(), whole_set())?;
        assert!(!complete.partial);
        for freshness in [Freshness::Offline, Freshness::Default] {
            let rows = engine.ranked_repos(
                "stellar",
                &RepoOptions {
                    freshness,
                    ..options.clone()
                },
            )?;
            assert!(!rows.partial, "{:?}", rows.warnings);
            assert_eq!(rows.data[0][AVAILABLE_FIELD]["weighted_points"], 800);
        }
        source.complete();
    }
    Ok(())
}

#[test]
fn single_repo_ranking_keeps_its_newer_prefix_over_an_older_complete_program_snapshot() -> Result<()>
{
    let mut store = Store::memory()?;
    let old = available_issue("old", REPO, Some(REPO_UUID), 100);
    let new = available_issue("new", REPO, Some(REPO_UUID), 200);
    let extra = available_issue("extra", REPO, Some(REPO_UUID), 50);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![old.clone()]),
        page(100, None, None, 1, vec![old]),
        Reply::Program,
        catalogue_page(
            Some("exact"),
            1,
            1,
            false,
            vec![repo_record(REPO, REPO_UUID, 9, 0)],
        ),
        page(1, None, None, 2, vec![new.clone()]),
        page(100, None, Some("repo-page-2"), 2, vec![new]),
        page(100, Some("repo-page-2"), None, 2, vec![extra]),
    ]);
    let broad = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &available_filter(),
        whole_set(),
    )?;
    assert!(!broad.partial);
    let options = RepoOptions {
        search: Some("exact".into()),
        ..ranked_by(RepoOrder::Weighted)
    };
    let interrupted = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 4,
            ..EngineConfig::default()
        },
    )
    .ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Fresh,
            ..options.clone()
        },
    )?;
    assert!(interrupted.partial);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let offline = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..options.clone()
        },
    )?;
    assert!(offline.partial);
    assert!(offline.data[0][AVAILABLE_FIELD].is_null());
    let resumed = engine.ranked_repos("stellar", &options)?;
    assert!(!resumed.partial);
    assert_eq!(resumed.data[0][AVAILABLE_FIELD]["weighted_points"], 1000);
    assert_eq!(
        source.repo_ids().last().and_then(Option::as_deref),
        Some(REPO_UUID)
    );
    source.complete();
    Ok(())
}

#[test]
fn repo_catalogue_is_sorted_across_upstream_pages_cached_and_teaches_repo_ids() -> Result<()> {
    let mut store = Store::memory()?;
    // Wave pins a featured repository ahead of its sort key, and a repository
    // can move to the next page between two requests.
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            Some("repo"),
            1,
            4,
            true,
            vec![
                repo_record("featured/repo", "featured-id", 1, 50),
                repo_record("mid/repo", "mid-id", 4, 0),
            ],
        ),
        catalogue_page(
            Some("repo"),
            2,
            4,
            true,
            vec![
                repo_record("mid/repo", "mid-id", 4, 0),
                repo_record(REPO, REPO_UUID, 9, 5),
            ],
        ),
        catalogue_page(
            Some("repo"),
            3,
            4,
            false,
            vec![repo_record("tied/repo", "tied-id", 4, 7)],
        ),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let options = RepoOptions {
        search: Some("  repo ".into()),
        languages: vec!["Rust".into(), "rust".into()],
        limit: 2,
        ..RepoOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    // Every name matches the search equally well, so the issue count decides.
    let matched = engine.ranked_repos("stellar", &options)?;
    assert_eq!(repo_names(&matched), [REPO, "mid/repo"]);
    let options = RepoOptions {
        sort: Some(RepoOrder::Issues),
        ..options
    };
    let first = engine.ranked_repos("stellar", &options)?;
    assert_eq!(repo_names(&first), [REPO, "mid/repo"]);
    assert_eq!(first.total, 4);
    assert!(!first.partial);
    // A plain listing never requests issues: availability is unknown, and one
    // hint names the command that fills it in.
    assert!(first
        .data
        .iter()
        .all(|record| record[AVAILABLE_FIELD].is_null()));
    assert_eq!(
        first.warnings,
        [format!(
            "available-issue counts are unknown until that scope is synced; run: {SYNC_AVAILABLE} (1 request per 100 available issues)"
        )]
    );

    // The next page continues where the first one stopped, from the cache.
    let second = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            page: 2,
            ..options.clone()
        },
    )?;
    assert_eq!(repo_names(&second), ["tied/repo", "featured/repo"]);
    assert_eq!(second.total, 4);
    assert_eq!(
        second.as_of.map(|at| at.timestamp_millis()),
        first.as_of.map(|at| at.timestamp_millis())
    );
    // The cached catalogue serves every sort key, limit, and page, also offline.
    let stars = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            sort: Some(RepoOrder::Stars),
            limit: 100,
            ..options.clone()
        },
    )?;
    assert_eq!(
        repo_names(&stars),
        ["featured/repo", "tied/repo", REPO, "mid/repo"]
    );
    assert!(!stars.partial);
    let beyond = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            page: 3,
            ..options.clone()
        },
    )?;
    assert!(beyond.data.is_empty() && !beyond.partial);
    assert_eq!(beyond.total, 4);
    // Another search is another catalogue.
    let uncached = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            search: None,
            ..options.clone()
        },
    )?;
    assert!(uncached.partial && uncached.data.is_empty());
    assert_eq!(uncached.total, 0);

    // Discovery already taught the UUID, so --repo needs no lookup request.
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let listing = engine.list("stellar", &filter, ListingOptions::default())?;
    assert_eq!(listing.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    source.complete();
    Ok(())
}

#[test]
fn search_without_a_sort_key_lists_the_closest_name_matches_first() -> Result<()> {
    let mut store = Store::memory()?;
    // Wave's search is a loose filter in its own order: featured fuzzy
    // matches with many issues come before the repositories named alike.
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            Some("micopay"),
            1,
            5,
            true,
            vec![
                repo_record("Emmy123222/Stellar-MicroPay", "emmy-id", 37, 0),
                repo_record("Flamki/stellarmind", "flamki-id", 24, 0),
                repo_record("Micopay/micopay-protocol", "protocol-id", 5, 0),
            ],
        ),
        catalogue_page(
            Some("micopay"),
            2,
            5,
            false,
            vec![
                repo_record("Micopay/micopay-cafe", "cafe-id", 3, 0),
                repo_record("Micopay/micopay", "micopay-id", 1, 0),
            ],
        ),
    ]);
    let options = RepoOptions {
        search: Some("micopay".into()),
        limit: 2,
        ..RepoOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let page = |engine: &mut Engine<'_, Fixture>, page: u32, sort: Option<RepoOrder>| {
        let listing = engine.ranked_repos(
            "stellar",
            &RepoOptions {
                page,
                sort,
                ..options.clone()
            },
        )?;
        assert_eq!(listing.total, 5);
        Ok::<_, anyhow::Error>(
            repo_names(&listing)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    };
    // The bare name equal to the search, then names starting with it, then
    // Wave's loose matches, each by issue count, paged locally.
    assert_eq!(
        page(&mut engine, 1, None)?,
        ["Micopay/micopay", "Micopay/micopay-protocol"]
    );
    assert_eq!(
        page(&mut engine, 2, None)?,
        ["Micopay/micopay-cafe", "Emmy123222/Stellar-MicroPay"]
    );
    assert_eq!(page(&mut engine, 3, None)?, ["Flamki/stellarmind"]);
    // An explicit key sorts every match instead.
    assert_eq!(
        page(&mut engine, 1, Some(RepoOrder::Issues))?,
        ["Emmy123222/Stellar-MicroPay", "Flamki/stellarmind"]
    );
    source.complete();
    Ok(())
}

#[test]
fn repo_catalogue_resumes_after_the_request_budget_runs_out() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            None,
            1,
            3,
            true,
            vec![
                repo_record("low/repo", "low-id", 1, 0),
                repo_record("mid/repo", "mid-id", 4, 0),
            ],
        ),
        catalogue_page(None, 2, 3, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
    ]);
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let options = RepoOptions::default();
    let partial =
        Engine::new(&mut store, &source, tight.clone()).ranked_repos("stellar", &options)?;
    // A subset is never presented as the globally sorted catalogue.
    assert!(partial.partial);
    assert_eq!(repo_names(&partial), ["mid/repo", "low/repo"]);
    assert_eq!(partial.total, 2);
    assert!(
        partial.warnings.contains(
            &"request budget reached after listing 2 of 3 repositories; sorting and paging cover only those 2; rerun to continue, or raise --max-requests".to_owned()
        ),
        "{:?}",
        partial.warnings
    );
    let offline = Engine::new(&mut store, &source, tight.clone()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..options.clone()
        },
    )?;
    assert!(offline.partial);
    assert_eq!(repo_names(&offline), ["mid/repo", "low/repo"]);
    assert!(
        offline.warnings.contains(
            &"only 2 of 3 repositories of an unfinished listing are cached; sorting and paging cover only those 2".to_owned()
        ),
        "{:?}",
        offline.warnings
    );

    // The rerun fetches only the missing page, then serves the cache.
    let resumed =
        Engine::new(&mut store, &source, tight.clone()).ranked_repos("stellar", &options)?;
    assert!(!resumed.partial);
    assert_eq!(repo_names(&resumed), [REPO, "mid/repo", "low/repo"]);
    assert_eq!(resumed.total, 3);
    let cached = Engine::new(&mut store, &source, tight).ranked_repos("stellar", &options)?;
    assert_eq!(repo_names(&cached), [REPO, "mid/repo", "low/repo"]);
    assert!(!cached.partial);
    source.complete();
    Ok(())
}

#[test]
fn complete_repo_catalogue_outlives_a_refresh_that_runs_out_of_budget() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        Reply::Program,
        catalogue_page(
            None,
            1,
            2,
            true,
            vec![repo_record("new/repo", "new-id", 20, 0)],
        ),
        catalogue_page(
            None,
            2,
            2,
            false,
            vec![repo_record("other/repo", "other-id", 3, 0)],
        ),
    ]);
    let config = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let complete = Engine::new(&mut store, &source, config.clone())
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert!(!complete.partial);
    let refreshed = Engine::new(&mut store, &source, config.clone()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Fresh,
            ..RepoOptions::default()
        },
    )?;
    assert_eq!(repo_names(&refreshed), [REPO]);
    assert!(refreshed.partial);
    assert_eq!(
        refreshed.warnings[..2],
        [
            "request budget reached before refreshing repository listing",
            "the unfinished refresh: request budget reached after listing 1 of 2 repositories; rerun without --fresh to continue, or raise --max-requests",
        ]
    );
    // Offline keeps serving the previous complete catalogue.
    let offline = Engine::new(&mut store, &source, config.clone()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..RepoOptions::default()
        },
    )?;
    assert_eq!(repo_names(&offline), [REPO]);
    // The advised rerun continues the refresh instead of serving that older
    // catalogue, which is still within its TTL.
    let continued = Engine::new(&mut store, &source, config)
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&continued), ["new/repo", "other/repo"]);
    assert!(!continued.partial, "{:?}", continued.warnings);
    source.complete();
    Ok(())
}

/// A catalogue page without Wave's count that still advertises the next one.
fn uncounted_page(page_number: u32, has_next: bool, data: Vec<Value>) -> Reply {
    Reply::Repos {
        search: None,
        page_number,
        limit: 100,
        page: Page {
            data,
            total: None,
            next_cursor: has_next.then(|| (page_number + 1).to_string()),
        },
    }
}

#[test]
fn repo_catalogue_follows_pages_of_duplicates_to_later_repositories() -> Result<()> {
    let mut store = Store::memory()?;
    let both = || {
        vec![
            repo_record(REPO, REPO_UUID, 9, 0),
            repo_record("mid/repo", "mid-id", 4, 0),
        ]
    };
    // Without a count, a page of repositories that moved is not the end.
    let source = Fixture::new([
        Reply::Program,
        uncounted_page(1, true, both()),
        uncounted_page(2, true, both()),
        uncounted_page(3, false, vec![repo_record("late/repo", "late-id", 1, 0)]),
    ]);
    let listing = Engine::new(&mut store, &source, EngineConfig::default())
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&listing), [REPO, "mid/repo", "late/repo"]);
    assert!(!listing.partial, "{:?}", listing.warnings);
    source.complete();
    Ok(())
}

#[test]
fn repo_catalogue_follows_duplicates_while_wave_counts_more() -> Result<()> {
    let mut store = Store::memory()?;
    let both = || {
        vec![
            repo_record(REPO, REPO_UUID, 9, 0),
            repo_record("mid/repo", "mid-id", 4, 0),
        ]
    };
    // Wave counts three; its second page repeats the first two.
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 3, true, both()),
        catalogue_page(None, 2, 3, true, both()),
        catalogue_page(
            None,
            3,
            3,
            false,
            vec![repo_record("late/repo", "late-id", 1, 0)],
        ),
    ]);
    let listing = Engine::new(&mut store, &source, EngineConfig::default())
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&listing), [REPO, "mid/repo", "late/repo"]);
    assert!(
        !listing.partial && listing.total_exact,
        "{:?}",
        listing.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn a_refresh_that_stalls_on_empty_pages_is_reported() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        // A --fresh refresh: empty pages that keep advertising another.
        Reply::Program,
        uncounted_page(1, true, Vec::new()),
        uncounted_page(2, true, Vec::new()),
        uncounted_page(3, true, Vec::new()),
    ]);
    Engine::new(&mut store, &source, EngineConfig::default())
        .ranked_repos("stellar", &RepoOptions::default())?;
    let refreshed = Engine::new(&mut store, &source, EngineConfig::default()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Fresh,
            ..RepoOptions::default()
        },
    )?;
    // The previous catalogue stands in, and the stall is disclosed.
    assert_eq!(repo_names(&refreshed), [REPO]);
    assert!(refreshed.partial);
    assert!(
        refreshed.warnings.iter().any(|warning| warning.contains(
            "Wave listed 3 pages in a row without a new repository but reports more after listing 0 repositories"
        )),
        "{:?}",
        refreshed.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn repo_catalogue_stops_as_unfinished_when_wave_keeps_reporting_another_page() -> Result<()> {
    let mut store = Store::memory()?;
    let both = || {
        vec![
            repo_record(REPO, REPO_UUID, 9, 0),
            repo_record("mid/repo", "mid-id", 4, 0),
        ]
    };
    let source = Fixture::new([
        Reply::Program,
        uncounted_page(1, true, both()),
        uncounted_page(2, true, both()),
        uncounted_page(3, true, both()),
        uncounted_page(4, true, both()),
        // A rerun continues after the last page it fetched.
        uncounted_page(5, false, vec![repo_record("late/repo", "late-id", 1, 0)]),
    ]);
    let listing = Engine::new(&mut store, &source, EngineConfig::default())
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&listing), [REPO, "mid/repo"]);
    assert_eq!(listing.total, 2);
    assert!(listing.partial);
    assert_eq!(
        listing.warnings[..1],
        ["Wave listed 3 pages in a row without a new repository but reports more after listing 2 repositories; sorting and paging cover only those 2; rerun to continue"]
    );
    let offline = Engine::new(&mut store, &source, EngineConfig::default()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..RepoOptions::default()
        },
    )?;
    assert!(offline.partial);
    let resumed = Engine::new(&mut store, &source, EngineConfig::default())
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&resumed), [REPO, "mid/repo", "late/repo"]);
    assert!(!resumed.partial, "{:?}", resumed.warnings);
    source.complete();
    Ok(())
}

#[test]
fn fresh_and_expired_runs_restart_an_unfinished_repo_catalogue() -> Result<()> {
    let mut store = Store::memory()?;
    let first_page = || {
        catalogue_page(
            None,
            1,
            3,
            true,
            vec![
                repo_record("low/repo", "low-id", 1, 0),
                repo_record("mid/repo", "mid-id", 4, 0),
            ],
        )
    };
    let source = Fixture::new([
        Reply::Program,
        first_page(),
        // --fresh never continues older pages, and refreshes the program too.
        Reply::Program,
        first_page(),
        // Neither does a run that finds those pages older than the TTL.
        first_page(),
        catalogue_page(None, 2, 3, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        // A --fresh run with enough budget replaces the cached catalogue.
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
    ]);
    let budget = |max_requests| EngineConfig {
        max_requests,
        ..EngineConfig::default()
    };
    let fresh = RepoOptions {
        freshness: Freshness::Fresh,
        ..RepoOptions::default()
    };
    let rerun = |listing: &RepoListing, how: &str| {
        let warning = format!(
            "request budget reached after listing 2 of 3 repositories; sorting and paging cover only those 2; {how} to continue, or raise --max-requests"
        );
        assert!(listing.partial);
        assert!(
            listing.warnings.contains(&warning),
            "{:?}",
            listing.warnings
        );
    };
    let cold = Engine::new(&mut store, &source, budget(2))
        .ranked_repos("stellar", &RepoOptions::default())?;
    rerun(&cold, "rerun");
    let refetched = Engine::new(&mut store, &source, budget(2)).ranked_repos("stellar", &fresh)?;
    rerun(&refetched, "rerun without --fresh");
    let expired = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..budget(1)
    };
    let restarted = Engine::new(&mut store, &source, expired)
        .ranked_repos("stellar", &RepoOptions::default())?;
    rerun(&restarted, "rerun");

    let resumed = Engine::new(&mut store, &source, budget(1))
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert!(!resumed.partial);
    assert_eq!(repo_names(&resumed), [REPO, "mid/repo", "low/repo"]);
    let replaced = Engine::new(&mut store, &source, budget(2)).ranked_repos("stellar", &fresh)?;
    assert!(!replaced.partial);
    assert_eq!(repo_names(&replaced), [REPO]);
    assert_eq!(replaced.total, 1);
    source.complete();
    Ok(())
}

#[test]
fn repo_catalogue_keeps_its_pages_when_wave_fails_mid_fetch() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            None,
            1,
            2,
            true,
            vec![repo_record("mid/repo", "mid-id", 4, 0)],
        ),
        Reply::RepoError,
        catalogue_page(None, 2, 2, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let error = engine
        .ranked_repos("stellar", &RepoOptions::default())
        .unwrap_err();
    assert!(error.to_string().contains("HTTP 500"), "{error:#}");
    // The failed page is the only one the rerun requests.
    let resumed = engine.ranked_repos("stellar", &RepoOptions::default())?;
    assert!(!resumed.partial);
    assert_eq!(repo_names(&resumed), [REPO, "mid/repo"]);
    source.complete();
    Ok(())
}

#[test]
fn repo_catalogue_shorter_than_waves_count_is_never_complete() -> Result<()> {
    let mut store = Store::memory()?;
    let both = || {
        vec![
            repo_record(REPO, REPO_UUID, 9, 0),
            repo_record("mid/repo", "mid-id", 4, 0),
        ]
    };
    // Wave counts three repositories, but its pages only ever show two.
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 3, true, both()),
        catalogue_page(None, 2, 3, true, both()),
        catalogue_page(None, 3, 3, true, both()),
        catalogue_page(None, 4, 3, true, both()),
        // The rerun continues; Wave's last page leaves the listing short.
        catalogue_page(None, 5, 3, false, Vec::new()),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let stalled = engine.ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&stalled), [REPO, "mid/repo"]);
    assert!(stalled.partial && !stalled.total_exact);
    assert!(
        stalled.warnings.contains(
            &"Wave listed 3 pages in a row without a new repository but reports more after listing 2 repositories; sorting and paging cover only those 2; rerun to continue".to_owned()
        ),
        "{:?}",
        stalled.warnings
    );
    let short = engine.ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&short), [REPO, "mid/repo"]);
    assert!(short.partial && !short.total_exact);
    assert!(
        short.warnings.contains(
            &"Wave counts 3 matching repositories but listed 2; sorting and paging cover only those 2; its pages may have shifted during the fetch, so rerun with --fresh to list them again".to_owned()
        ),
        "{:?}",
        short.warnings
    );
    // Nothing was stored as complete: offline it is still unfinished.
    let offline = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..RepoOptions::default()
        },
    )?;
    assert!(offline.partial && !offline.total_exact);
    source.complete();
    Ok(())
}

fn available_issue(id: &str, repo: &str, repo_id: Option<&str>, points: u32) -> Value {
    let mut value = issue(id, points, false, RECENT);
    value["repo"] = json!({ "gitHubRepoFullName": repo, "id": repo_id });
    value["pointsMultiplier"] = json!(4);
    value
}

#[test]
fn ranking_over_budget_does_not_offer_a_repo_flag_that_repos_lacks() -> Result<()> {
    let config = || EngineConfig {
        max_requests: 5,
        ..EngineConfig::default()
    };
    // 2,000 available issues take 20 pages: more than the budget allows.
    let probe = || {
        page(
            1,
            None,
            None,
            2000,
            vec![available_issue("a", REPO, None, 100)],
        )
    };
    let hint = "rerun once with --max-requests";
    let narrow = "or narrow with --repo OWNER/REPO";

    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        probe(),
    ]);
    let error = Engine::new(&mut store, &source, config())
        .ranked_repos("stellar", &ranked_by(RepoOrder::Available))
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.starts_with("could not sync the available issues that rank the repositories: scope needs about 20 page requests"),
        "{message}"
    );
    assert!(message.contains(hint), "{message}");
    assert!(
        message.ends_with("(later runs sync incrementally)"),
        "{message}"
    );
    assert!(!message.contains("--repo"), "{message}");
    source.complete();

    // `issues` and `sync` do have --repo, and keep the full hint.
    let mut store = Store::memory()?;
    let source = Fixture::new([Reply::Program, probe()]);
    let error = Engine::new(&mut store, &source, config())
        .list(
            "stellar",
            &available_filter(),
            ListingOptions {
                sync: true,
                ..ListingOptions::default()
            },
        )
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains(hint) && message.ends_with(narrow),
        "{message}"
    );
    source.complete();
    Ok(())
}

#[test]
fn repos_join_available_issues_from_the_cached_scope_and_rank_by_them() -> Result<()> {
    let mut store = Store::memory()?;
    let issues = vec![
        available_issue("a", REPO, Some(REPO_UUID), 100),
        // Issues without a repository UUID join by name, in any letter case.
        available_issue("b", "MID/Repo", None, 50),
        available_issue("c", "mid/repo", None, 50),
        available_issue("d", "mid/repo", None, 50),
        // Wave lagging behind a PR does not make the issue available.
        issue("e", 900, true, RECENT),
    ];
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(
            None,
            1,
            3,
            false,
            vec![
                repo_record(REPO, REPO_UUID, 9, 0),
                repo_record("mid/repo", "mid-id", 4, 0),
                repo_record("idle/repo", "idle-id", 6, 0),
            ],
        ),
        // Only an availability sort key syncs the scope: a probe and its pages.
        page(1, None, None, 5, vec![issues[0].clone()]),
        page(100, None, None, 5, issues.clone()),
        // A ranked --fresh run that finds only one repository refreshes
        // its narrower issue scope.
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        page(1, None, None, 1, vec![issues[0].clone()]),
        page(100, None, None, 1, vec![issues[0].clone()]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let plain = engine.ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&plain), [REPO, "idle/repo", "mid/repo"]);
    assert!(plain
        .data
        .iter()
        .all(|record| record[AVAILABLE_FIELD].is_null()));
    assert!(source.queries().is_empty());

    let ranked = engine.ranked_repos("stellar", &ranked_by(RepoOrder::Available))?;
    assert_eq!(repo_names(&ranked), ["mid/repo", REPO, "idle/repo"]);
    assert!(!ranked.partial);
    assert!(ranked.warnings.is_empty(), "{:?}", ranked.warnings);
    let counts = |listing: &RepoListing, index: usize| {
        let available = &listing.data[index][AVAILABLE_FIELD];
        assert!(available["as_of"].is_string());
        (
            available["issues"].as_u64().unwrap(),
            available["points"].as_u64().unwrap(),
            available["weighted_points"].as_u64().unwrap(),
        )
    };
    assert_eq!(counts(&ranked, 0), (3, 150, 600));
    assert_eq!(counts(&ranked, 1), (1, 100, 400));
    // A repository without a group has no available issues, which is known.
    assert_eq!(counts(&ranked, 2), (0, 0, 0));
    // The record itself stays as Wave sent it.
    assert_eq!(ranked.data[0]["issueCount"], 4);
    assert_eq!(ranked.data[0]["repo"]["id"], "mid-id");
    let synced = source.queries();
    assert_eq!(synced.len(), 2);
    assert_eq!(synced[1].state.as_deref(), Some("open"));
    assert_eq!(synced[1].has_pr, Some(false));
    assert_eq!(synced[1].assigned_applicant, Some(false));

    // Every later listing joins the same scope from the cache.
    let weighted = engine.ranked_repos("stellar", &ranked_by(RepoOrder::Weighted))?;
    assert_eq!(repo_names(&weighted), ["mid/repo", REPO, "idle/repo"]);
    let plain = engine.ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&plain), [REPO, "idle/repo", "mid/repo"]);
    assert_eq!(counts(&plain, 0), (1, 100, 400));
    assert_eq!(counts(&plain, 2), (3, 150, 600));
    assert!(plain.warnings.is_empty(), "{:?}", plain.warnings);

    let fresh = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Fresh,
            ..ranked_by(RepoOrder::Weighted)
        },
    )?;
    assert_eq!(repo_names(&fresh), [REPO]);
    assert_eq!(counts(&fresh, 0), (1, 100, 400));
    assert!(!fresh.partial && fresh.warnings.is_empty());
    assert_eq!(
        source.repo_ids(),
        [None, None, Some(REPO_UUID.into()), Some(REPO_UUID.into())]
    );
    source.complete();
    Ok(())
}

#[test]
fn ranked_repos_fetch_the_program_once_when_it_is_missing_or_stale() -> Result<()> {
    let mut store = Store::memory()?;
    let issues = vec![available_issue("a", REPO, Some(REPO_UUID), 100)];
    let source = Fixture::new([
        // A cold --fresh run: the program, the catalogue, then the probe and
        // page of the available-issue scope, each once.
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        page(1, None, None, 1, issues.clone()),
        page(100, None, None, 1, issues),
        // A stale program record is refreshed once; the rest is fresh.
        Reply::Program,
    ]);
    let ranked = ranked_by(RepoOrder::Available);
    let cold = Engine::new(&mut store, &source, EngineConfig::default()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Fresh,
            ..ranked.clone()
        },
    )?;
    assert_eq!(cold.data[0][AVAILABLE_FIELD]["issues"], 1);
    assert!(
        !cold.partial && cold.warnings.is_empty(),
        "{:?}",
        cold.warnings
    );

    let stale_program = EngineConfig {
        program_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let stale = Engine::new(&mut store, &source, stale_program).ranked_repos("stellar", &ranked)?;
    assert_eq!(stale.data[0][AVAILABLE_FIELD]["issues"], 1);
    assert!(
        !stale.partial && stale.warnings.is_empty(),
        "{:?}",
        stale.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn ranking_by_available_issues_obeys_the_budget_and_offline_rules() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 9, 0)]),
        // The probe reveals more pages than the budget has left.
        page(
            1,
            None,
            Some("next"),
            900,
            vec![available_issue("a", REPO, Some(REPO_UUID), 100)],
        ),
    ]);
    let tight = EngineConfig {
        max_requests: 5,
        ..EngineConfig::default()
    };
    let ranked = ranked_by(RepoOrder::Weighted);
    let error = Engine::new(&mut store, &source, tight.clone())
        .ranked_repos("stellar", &ranked)
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.starts_with("could not sync the available issues that rank the repositories: "),
        "{message}"
    );
    assert!(message.contains("--max-requests"), "{message}");

    // The catalogue stayed cached, and the probe taught the hint its cost:
    // the sync reuses that recent probe, so only its 9 pages remain.
    let sync_repo = format!("{SYNC_AVAILABLE} --repo {REPO}");
    let hint = |cost: &str| {
        format!(
            "available-issue counts are unknown until that scope is synced; run: {sync_repo} ({cost})"
        )
    };
    let plain = Engine::new(&mut store, &source, tight.clone())
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(repo_names(&plain), [REPO]);
    assert_eq!(plain.warnings, [hint("about 9 requests")]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..available_filter()
    };
    let sync = ListingOptions {
        sync: true,
        limit: 1,
        ..ListingOptions::default()
    };
    let explained =
        Engine::new(&mut store, &source, tight.clone()).explain("stellar", &filter, sync)?;
    assert_eq!(explained.next_run.and_then(|run| run.requests), Some(9));
    // Past the listing TTL the probe is sent again, and the hint counts it.
    let expired = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..tight.clone()
    };
    let stale = Engine::new(&mut store, &source, expired.clone()).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..RepoOptions::default()
        },
    )?;
    assert!(
        stale.warnings.contains(&hint("about 10 requests")),
        "{:?}",
        stale.warnings
    );
    let explained = Engine::new(&mut store, &source, expired).explain("stellar", &filter, sync)?;
    assert_eq!(explained.next_run.and_then(|run| run.requests), Some(10));
    // Offline cannot sync: the order falls back to Wave's count, as partial.
    let offline = Engine::new(&mut store, &source, tight).ranked_repos(
        "stellar",
        &RepoOptions {
            freshness: Freshness::Offline,
            ..ranked
        },
    )?;
    assert!(offline.partial);
    assert!(offline.data[0][AVAILABLE_FIELD].is_null());
    assert!(
        offline.warnings.contains(&format!(
            "repositories are not ranked by available issues because that scope is not completely synced; rerun to continue, or run: {sync_repo}"
        )),
        "{:?}",
        offline.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn unfinished_or_stale_available_issue_scopes_are_reported_not_trusted() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        // A scope sync that outgrows its estimate and runs out of budget.
        page(
            1,
            None,
            None,
            100,
            vec![available_issue("a", REPO, Some(REPO_UUID), 100)],
        ),
        page(
            100,
            None,
            Some("next"),
            100,
            vec![available_issue("a", REPO, Some(REPO_UUID), 100)],
        ),
        catalogue_page(
            None,
            1,
            2,
            false,
            vec![
                repo_record(REPO, REPO_UUID, 9, 0),
                repo_record("idle/repo", "idle-id", 4, 0),
            ],
        ),
        // Ranking continues the sync from its cursor.
        page(
            100,
            Some("next"),
            None,
            2,
            vec![available_issue("b", REPO, Some(REPO_UUID), 50)],
        ),
        catalogue_page(
            None,
            1,
            2,
            false,
            vec![
                repo_record(REPO, REPO_UUID, 9, 0),
                repo_record("idle/repo", "idle-id", 4, 0),
            ],
        ),
    ]);
    let unfinished = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 3,
            ..EngineConfig::default()
        },
    )
    .list(
        "stellar",
        &available_filter(),
        ListingOptions {
            sync: true,
            ..ListingOptions::default()
        },
    )?;
    assert!(unfinished.partial);

    // The first page alone would undercount, so nothing is joined yet. The
    // sync resumes from its cursor: the one page left, no probe.
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let plain = engine.ranked_repos("stellar", &RepoOptions::default())?;
    assert!(plain.data[0][AVAILABLE_FIELD].is_null());
    assert!(!plain.partial);
    assert_eq!(
        plain.warnings,
        [format!(
            "available-issue counts are unknown until that scope is synced; run: {SYNC_AVAILABLE} (about 1 request)"
        )]
    );
    let ranked = engine.ranked_repos(
        "stellar",
        &RepoOptions {
            limit: 1,
            ..ranked_by(RepoOrder::Available)
        },
    )?;
    assert_eq!(ranked.data.len(), 1);
    assert_eq!(ranked.total, 2);
    assert_eq!(ranked.data[0][AVAILABLE_FIELD]["issues"], 2);
    assert_eq!(ranked.data[0][AVAILABLE_FIELD]["weighted_points"], 600);
    assert!(!ranked.partial && ranked.warnings.is_empty());

    // Past the listing TTL a plain listing keeps the counts and dates them.
    let expired = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let stale = Engine::new(&mut store, &source, expired)
        .ranked_repos("stellar", &RepoOptions::default())?;
    assert_eq!(stale.data[0][AVAILABLE_FIELD]["issues"], 2);
    assert!(!stale.partial);
    let [warning] = stale.warnings.as_slice() else {
        panic!("{:?}", stale.warnings);
    };
    assert!(
        warning.starts_with("available-issue counts are as of 2")
            && warning.ends_with(&format!("Z; refresh them with: {SYNC_AVAILABLE}")),
        "{warning}"
    );
    source.complete();
    Ok(())
}

#[test]
fn concurrent_scope_serves_cache_without_fetching_the_same_page() -> Result<()> {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    const CHILD_CACHE: &str = "DWAVE_ENGINE_TEST_CHILD_CACHE";
    let filter = Filter::default();
    let options = ListingOptions {
        freshness: Freshness::Fresh,
        ..ListingOptions::default()
    };
    if let Some(path) = std::env::var_os(CHILD_CACHE) {
        let mut store = Store::open(path)?;
        let source = Fixture::new([Reply::Program]);
        let result = Engine::new(&mut store, &source, EngineConfig::default())
            .list("stellar", &filter, options)?;
        assert_eq!(ids(&result), ["cached"]);
        assert!(result.partial);
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("another process")));
        source.complete();
        return Ok(());
    }

    // Retain the tiny fixture in Cargo's test artifact directory.
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("scope-lock-{}-{unique}", std::process::id()))
        .join("cache.db");
    {
        let mut store = Store::open(&path)?;
        let source = Fixture::new([
            Reply::Program,
            page(20, None, None, 1, vec![issue("cached", 1, false, RECENT)]),
        ]);
        Engine::new(&mut store, &source, EngineConfig::default()).list(
            "stellar",
            &filter,
            ListingOptions::default(),
        )?;
        source.complete();
    }

    struct HoldingSource {
        ready: Sender<()>,
        release: Receiver<()>,
    }

    impl WaveSource for HoldingSource {
        fn program(&self, _: &str) -> Result<Value> {
            Ok(json!({"id": PROGRAM}))
        }

        fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
            panic!("unexpected waves API request");
        }

        fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> Result<Page<Value>> {
            self.ready.send(())?;
            self.release.recv_timeout(Duration::from_secs(10))?;
            Ok(Page {
                data: vec![issue("updated", 10, false, RECENT)],
                total: Some(1),
                next_cursor: None,
            })
        }

        fn issue(&self, _: &str) -> Result<Option<Value>> {
            panic!("unexpected issue API request");
        }
    }

    let (ready, entered) = channel();
    let (release, pending) = channel();
    let writer_path = path.clone();
    let refresh_thread = thread::spawn(move || -> Result<()> {
        let mut store = Store::open(writer_path)?;
        let source = HoldingSource {
            ready,
            release: pending,
        };
        let result = Engine::new(&mut store, &source, EngineConfig::default())
            .list("stellar", &filter, options)?;
        assert!(!result.partial);
        assert_eq!(ids(&result), ["updated"]);
        Ok(())
    });
    entered.recv_timeout(Duration::from_secs(10))?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "engine_cache::concurrent_scope_serves_cache_without_fetching_the_same_page",
        ])
        .env(CHILD_CACHE, path)
        .output();
    release.send(())?;
    refresh_thread.join().expect("refresh worker panicked")?;
    let child = child?;
    assert!(
        child.status.success(),
        "competing process failed: {}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    Ok(())
}

fn unassigned() -> Filter {
    Filter {
        assigned: Some(false),
        has_pr: Some(false),
        ..Filter::default()
    }
}

fn whole_set() -> ListingOptions {
    ListingOptions {
        all: true,
        // A whole-set listing ignores the page window.
        limit: 1,
        page: 3,
        ..ListingOptions::default()
    }
}

#[test]
fn whole_set_listing_returns_every_match_across_pages() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 150, vec![issue("a", 1, false, RECENT)]),
        page(
            100,
            None,
            Some("page2"),
            150,
            vec![issue("a", 1, false, RECENT), issue("b", 2, true, RECENT)],
        ),
        page(
            100,
            Some("page2"),
            None,
            4,
            vec![issue("c", 3, false, RECENT), issue("d", 4, false, RECENT)],
        ),
    ]);
    let filter = Filter {
        has_pr: Some(false),
        ..Filter::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let listing = engine.list("stellar", &filter, whole_set())?;
    assert_eq!(listing.plan.mode, Mode::ScopedSync);
    assert!(listing.plan.all);
    assert!(!listing.partial);
    assert_eq!(listing.total, 3);
    assert_eq!(ids(&listing), ["a", "c", "d"]);
    let error = engine
        .list(
            "stellar",
            &filter,
            ListingOptions {
                new_since_last: true,
                ..whole_set()
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("whole-set"), "{error}");
    source.complete();
    Ok(())
}

#[test]
fn whole_set_after_a_scope_sync_is_served_from_the_cache() -> Result<()> {
    let mut store = Store::memory()?;
    let rows = vec![
        issue("a", 10, false, RECENT),
        issue("b", 30, false, RECENT),
        issue("c", 20, false, RECENT),
    ];
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 3, rows[..1].to_vec()),
        page(100, None, None, 3, rows),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let sync = ListingOptions {
        sync: true,
        limit: 1,
        ..ListingOptions::default()
    };
    let cold = engine.explain("stellar", &unassigned(), whole_set())?;
    assert_eq!(
        (cold.cached, cold.fresh, cold.next_sync),
        (Some(false), Some(false), Some(NextSync::Full))
    );
    assert_eq!(cold.estimated_requests, None);
    // Nothing is cached, so the size and the next run's cost are unknown,
    // but not what precedes the pages.
    let next = cold.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (None, Bound::Unknown));
    assert_eq!((next.program, next.probe, next.pages), (1, 1, None));
    let synced = engine.list("stellar", &unassigned(), sync)?;
    assert_eq!(synced.total, 3);

    // `dwave sync --scope unassigned` and the rollup share one scope key, so
    // the rollup needs no listing request, in any sort order.
    let options = ListingOptions {
        sort: Sort::Points,
        ..whole_set()
    };
    let explained = engine.explain("stellar", &unassigned(), options)?;
    assert_eq!(explained.mode, Mode::ScopedSync);
    assert!(explained.all);
    assert_eq!(explained.max_requests, 50);
    // The estimate is the size of a full sync; a fresh cache costs nothing.
    assert_eq!(explained.estimated_requests, Some(1));
    assert_eq!(explained.estimate_basis, Some(EstimateBasis::Scope));
    assert_eq!(
        (explained.cached, explained.fresh, explained.next_sync),
        (Some(true), Some(true), Some(NextSync::Cached))
    );
    let next = explained.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(0), Bound::Exact));
    assert_eq!(explained.suggested_max_requests, None);
    let listing = engine.list("stellar", &unassigned(), options)?;
    assert!(!listing.partial);
    assert_eq!(ids(&listing), ["b", "c", "a"]);
    assert_eq!(listing.total, 3);
    let offline = engine.list(
        "stellar",
        &unassigned(),
        ListingOptions {
            freshness: Freshness::Offline,
            ..options
        },
    )?;
    assert!(!offline.partial);
    assert_eq!(ids(&offline), ["b", "c", "a"]);
    assert_eq!(source.queries().len(), 2);
    source.complete();
    Ok(())
}

#[test]
fn offline_whole_set_can_use_a_complete_broader_listing() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            20,
            None,
            None,
            3,
            vec![
                issue("a", 4, false, RECENT),
                issue("b", 2, false, RECENT),
                issue("has-pr", 9, true, RECENT),
            ],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.list("stellar", &Filter::default(), ListingOptions::default())?;
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..whole_set()
    };
    let filter = Filter {
        has_pr: Some(false),
        ..Filter::default()
    };
    let explained = engine.explain("stellar", &filter, offline)?;
    assert_eq!(explained.cached, Some(true));
    assert_eq!(explained.next_sync, Some(NextSync::Cached));
    // Online, the exact scope is cold, so the broader cache is not "fresh".
    assert_eq!(explained.fresh, Some(false));
    let online = engine.explain("stellar", &filter, whole_set())?;
    assert_eq!(
        (online.cached, online.fresh, online.next_sync),
        (Some(false), Some(false), Some(NextSync::Full))
    );
    let listing = engine.list("stellar", &filter, offline)?;
    assert!(listing.partial && !listing.total_exact);
    assert_eq!(listing.total, 2);
    assert_eq!(ids(&listing), ["a", "b"]);
    source.complete();
    Ok(())
}

#[test]
fn budget_limited_whole_set_is_partial_and_says_how_much_is_cached() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 100, vec![issue("a", 1, false, RECENT)]),
        page(
            100,
            None,
            Some("resume-here"),
            100,
            vec![issue("a", 1, false, RECENT), issue("b", 1, false, RECENT)],
        ),
        page(
            100,
            Some("resume-here"),
            None,
            3,
            vec![issue("c", 1, false, RECENT)],
        ),
    ]);
    // The program and the probe leave one request: the first page only.
    let tight = EngineConfig {
        max_requests: 3,
        ..EngineConfig::default()
    };
    let filter = unassigned();
    let partial = Engine::new(&mut store, &source, tight).list("stellar", &filter, whole_set())?;
    assert!(partial.partial);
    assert_eq!(ids(&partial), ["a", "b"]);
    for expected in [
        "request budget reached",
        "results cover only the 2 of ~100 scope issues cached so far; rerun to continue the sync",
    ] {
        assert!(
            partial
                .warnings
                .iter()
                .any(|warning| warning.contains(expected)),
            "{:?}",
            partial.warnings
        );
    }

    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let explained = engine.explain("stellar", &filter, whole_set())?;
    assert_eq!(
        (explained.cached, explained.fresh, explained.next_sync),
        (Some(true), Some(false), Some(NextSync::Resume))
    );
    // 2 of ~100 issues are stored: one more page, and no probe.
    let next = explained.next_run.expect("explain forecasts the next run");
    assert_eq!(
        (next.probe, next.pages, next.requests),
        (0, Some(1), Some(1))
    );
    assert_eq!(next.bound, Bound::About);
    let resumed = engine.list("stellar", &filter, whole_set())?;
    assert!(!resumed.partial);
    assert!(resumed.warnings.is_empty(), "{:?}", resumed.warnings);
    assert_eq!(ids(&resumed), ["a", "b", "c"]);
    source.complete();
    Ok(())
}

#[test]
fn whole_set_without_budget_for_the_probe_says_nothing_is_cached() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([Reply::Program]);
    let config = EngineConfig {
        max_requests: 1,
        ..EngineConfig::default()
    };
    let listing =
        Engine::new(&mut store, &source, config).list("stellar", &unassigned(), whole_set())?;
    assert!(listing.partial);
    assert!(listing.data.is_empty());
    assert!(
        listing
            .warnings
            .iter()
            .any(|warning| warning.starts_with("no part of this scope is cached yet")),
        "{:?}",
        listing.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn explain_budget_hint_sets_aside_a_stale_program_refresh_and_the_probe() -> Result<()> {
    let mut store = Store::memory()?;
    // 4,900 issues need 49 pages, one less than the default budget of 50.
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 4_900, Vec::new()),
        Reply::Program,
        page(1, None, None, 4_900, Vec::new()),
    ]);
    let filter = unassigned();
    let error = Engine::new(&mut store, &source, EngineConfig::default())
        .list("stellar", &filter, whole_set())
        .unwrap_err()
        .to_string();
    assert!(error.contains("49 page requests"), "{error}");
    assert!(error.contains("--max-requests 60 "), "{error}");

    // That run stored its probe and the program is cached, so a prompt rerun
    // has the whole budget for the 49 pages.
    let warm = Engine::new(&mut store, &source, EngineConfig::default()).explain(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert_eq!(warm.next_sync, Some(NextSync::Full));
    assert_eq!(warm.estimated_requests, Some(49));
    assert_eq!(warm.estimate_basis, Some(EstimateBasis::Probe));
    assert_eq!(warm.page_budget, Some(50));
    assert_eq!(warm.suggested_max_requests, None);
    let next = warm.next_run.expect("explain forecasts the next run");
    assert_eq!((next.probe, next.requests), (0, Some(49)));

    // Once the stored probe has expired, a probe precedes the pages again.
    let expired = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let reprobe = Engine::new(&mut store, &source, expired.clone()).explain(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert_eq!(reprobe.estimate_basis, Some(EstimateBasis::Scope));
    assert_eq!(reprobe.page_budget, Some(49));
    assert_eq!(reprobe.suggested_max_requests, None);
    let next = reprobe.next_run.expect("explain forecasts the next run");
    assert_eq!((next.probe, next.requests), (1, Some(50)));

    // A stale program costs one more request, so the same 49 pages no longer
    // fit, and explain agrees with the engine's own error.
    let stale_program = EngineConfig {
        program_ttl: Duration::ZERO,
        ..expired
    };
    let stale = Engine::new(&mut store, &source, stale_program.clone()).explain(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert_eq!(stale.next_sync, Some(NextSync::Full));
    assert_eq!(stale.page_budget, Some(48));
    assert_eq!(serde_json::to_value(&stale)?["page_budget"], 48);
    assert_eq!(stale.suggested_max_requests, Some(60));
    let next = stale.next_run.expect("explain forecasts the next run");
    assert_eq!((next.program, next.probe, next.requests), (1, 1, Some(51)));
    let error = Engine::new(&mut store, &source, stale_program)
        .list("stellar", &filter, whole_set())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("49 page requests after the probe"),
        "{error}"
    );
    assert!(error.contains("with 48 remaining"), "{error}");
    assert!(error.contains("--max-requests 60 "), "{error}");
    source.complete();
    Ok(())
}

#[test]
fn explain_budget_hint_counts_requests_the_engine_already_spent() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([Reply::Program]);
    let config = EngineConfig {
        max_requests: 5,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    engine.program("stellar", Freshness::Fresh)?;
    // One request is spent and the program is cached, so the probe leaves 3.
    let plan = engine.explain("stellar", &unassigned(), whole_set())?;
    assert_eq!(plan.next_sync, Some(NextSync::Full));
    assert_eq!(plan.page_budget, Some(3));
    source.complete();
    Ok(())
}

#[test]
fn explain_counts_a_repo_lookup_against_the_page_budget() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..unassigned()
    };
    let plan = Engine::new(&mut store, &source, EngineConfig::default()).explain(
        "stellar",
        &filter,
        whole_set(),
    )?;
    // A cold program (1) and the repo search (1) precede the probe (1).
    assert_eq!(plan.next_sync, Some(NextSync::Full));
    assert_eq!(plan.page_budget, Some(47));
    source.complete();
    Ok(())
}

#[test]
fn explain_measures_an_unsynced_scope_and_the_run_reuses_the_probe() -> Result<()> {
    let mut store = Store::memory()?;
    let rows = [issue("a", 1, false, RECENT), issue("b", 1, false, RECENT)];
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 150, rows[..1].to_vec()),
        page(100, None, Some("p2"), 150, rows[..1].to_vec()),
        page(100, Some("p2"), None, 2, rows[1..].to_vec()),
    ]);
    let filter = unassigned();
    let tight = EngineConfig {
        max_requests: 3,
        ..EngineConfig::default()
    };
    let (plan, warnings) = Engine::new(&mut store, &source, tight.clone()).explain_measured(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert!(warnings.is_empty(), "{warnings:?}");
    // The cold program record and the probe, both through the request budget.
    assert_eq!(
        plan.measured,
        Some(Measured {
            schedule: None,
            requests: 2,
            program: true,
            repo_lookup: 0,
            probe: true,
        })
    );
    assert_eq!(
        (plan.estimated_requests, plan.estimated_issues),
        (Some(2), Some(150))
    );
    assert_eq!(plan.estimate_basis, Some(EstimateBasis::Probe));
    assert_eq!(
        (plan.cached, plan.fresh, plan.next_sync),
        (Some(false), Some(false), Some(NextSync::Full))
    );
    // The next run starts with its whole budget and repeats neither request.
    assert_eq!(plan.page_budget, Some(3));
    assert_eq!(plan.suggested_max_requests, None);
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.program, next.probe, next.pages), (0, 0, Some(2)));
    assert_eq!((next.requests, next.bound), (Some(2), Bound::About));
    assert_eq!(serde_json::to_value(&plan)?["measured"]["requests"], 2);
    assert_eq!(serde_json::to_value(&plan)?["next_run"]["requests"], 2);

    // The measurement is stored, so explaining again is free.
    let (again, warnings) = Engine::new(&mut store, &source, tight.clone()).explain_measured(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(again.measured, None);
    assert_eq!(again.estimated_requests, Some(2));
    assert_eq!(source.queries().len(), 1);

    // Two requests are exactly the two pages: the run sends no second probe.
    let two = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, two);
    let listing = engine.list("stellar", &filter, whole_set())?;
    assert!(!listing.partial);
    assert_eq!(ids(&listing), ["a", "b"]);
    let limits: Vec<_> = source.queries().iter().map(|query| query.limit).collect();
    assert_eq!(limits, [1, 100, 100]);
    source.complete();

    // Fresh cache: the size of a full sync is still two pages, the cost is zero.
    let (fresh, _) = Engine::new(&mut store, &source, tight).explain_measured(
        "stellar",
        &filter,
        whole_set(),
    )?;
    assert_eq!(fresh.measured, None);
    assert_eq!(fresh.estimated_requests, Some(2));
    assert_eq!(fresh.next_sync, Some(NextSync::Cached));
    let next = fresh.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(0), Bound::Exact));
    Ok(())
}

#[test]
fn explain_sizes_an_unsynced_scope_from_the_same_querys_page_listing() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            1,
            None,
            Some("next"),
            2_412,
            vec![issue("a", 1, false, RECENT)],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let one = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    engine.list("stellar", &Filter::default(), one)?;

    // `--all` syncs the query that page listing already counted.
    let (plan, warnings) = engine.explain_measured("stellar", &Filter::default(), whole_set())?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(plan.mode, Mode::ScopedSync);
    assert_eq!(plan.measured, None);
    assert_eq!(
        (plan.estimated_requests, plan.estimated_issues),
        (Some(25), Some(2_412))
    );
    assert_eq!(plan.estimate_basis, Some(EstimateBasis::Listing));
    assert_eq!(plan.next_sync, Some(NextSync::Full));
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.probe, next.pages), (1, Some(25)));
    assert_eq!((next.requests, next.bound), (Some(26), Bound::About));
    source.complete();
    Ok(())
}

#[test]
fn explain_bounds_an_unsynced_scope_by_a_broader_one_until_it_is_measured() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            1,
            None,
            Some("next"),
            2_412,
            vec![issue("a", 1, false, RECENT)],
        ),
        page(1, None, None, 300, vec![issue("a", 1, false, RECENT)]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let one = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    engine.list("stellar", &Filter::default(), one)?;

    // Open issues without a PR or an applicant are a subset of the open ones.
    let filter = unassigned();
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..whole_set()
    };
    let (bounded, warnings) = engine.explain_measured("stellar", &filter, offline)?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(bounded.measured, None);
    assert_eq!(bounded.estimated_requests, Some(25));
    assert_eq!(bounded.estimate_basis, Some(EstimateBasis::UpperBound));
    let next = bounded.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(0), Bound::Exact));
    let online = engine.explain("stellar", &filter, whole_set())?;
    assert_eq!(online.estimate_basis, Some(EstimateBasis::UpperBound));
    let next = online.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(26), Bound::AtMost));
    assert_eq!(source.queries().len(), 1);

    // Online, the probe replaces the loose bound with the real size.
    let (measured, warnings) = engine.explain_measured("stellar", &filter, whole_set())?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        measured.measured,
        Some(Measured {
            schedule: None,
            requests: 1,
            program: false,
            repo_lookup: 0,
            probe: true,
        })
    );
    assert_eq!(
        (measured.estimated_requests, measured.estimated_issues),
        (Some(3), Some(300))
    );
    assert_eq!(measured.estimate_basis, Some(EstimateBasis::Probe));
    let next = measured.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(3), Bound::About));
    assert_eq!(
        source.queries()[1].assigned_applicant,
        Some(false),
        "the probe measures the explained scope"
    );
    source.complete();
    Ok(())
}

#[test]
fn explain_resolves_the_repository_before_measuring_its_scope() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 7, 0)],
        ),
        page(1, None, None, 7, vec![repo_issue("a", 5)]),
        page(100, None, None, 7, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..unassigned()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let (plan, warnings) = engine.explain_measured("stellar", &filter, whole_set())?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        plan.measured,
        Some(Measured {
            schedule: None,
            requests: 3,
            program: true,
            repo_lookup: 1,
            probe: true,
        })
    );
    assert_eq!(plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(plan.estimated_requests, Some(1));
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!(
        (next.repo_lookup, next.probe, next.requests),
        (0, 0, Some(1))
    );

    // The run repeats neither the lookup nor the probe.
    let listing = engine.list("stellar", &filter, whole_set())?;
    assert_eq!(ids(&listing), ["a"]);
    assert_eq!(source.repo_ids(), vec![Some(REPO_UUID.to_owned()); 2]);
    source.complete();
    Ok(())
}

#[test]
fn explain_probe_of_an_empty_scope_is_its_whole_sync() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([Reply::Program, page(1, None, None, 0, Vec::new())]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let (plan, warnings) = engine.explain_measured("stellar", &unassigned(), whole_set())?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(plan.measured.map(|spent| spent.requests), Some(2));
    assert_eq!(
        (plan.estimated_requests, plan.estimated_issues),
        (Some(0), Some(0))
    );
    // As in a run, nothing is left to fetch after a probe that found nothing.
    assert_eq!(
        (plan.cached, plan.fresh, plan.next_sync),
        (Some(true), Some(true), Some(NextSync::Cached))
    );
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(0), Bound::Exact));
    let listing = engine.list("stellar", &unassigned(), whole_set())?;
    assert!(!listing.partial);
    assert!(listing.data.is_empty());
    assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);

    // A forced resync of the empty scope is again one probe and no page.
    let full = engine.explain(
        "stellar",
        &unassigned(),
        ListingOptions {
            full: true,
            ..whole_set()
        },
    )?;
    assert_eq!(full.next_sync, Some(NextSync::Full));
    let next = full.next_run.expect("explain forecasts the next run");
    assert_eq!(
        (next.probe, next.pages, next.requests),
        (1, Some(0), Some(1))
    );
    source.complete();
    Ok(())
}

#[test]
fn explain_reports_a_failed_probe_without_claiming_a_measurement() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        Reply::BeforeListing(Box::new(|| anyhow::bail!("HTTP 500 from Wave API"))),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let (plan, warnings) = engine.explain_measured("stellar", &unassigned(), whole_set())?;
    assert_eq!(
        warnings,
        ["could not measure this scope: HTTP 500 from Wave API"]
    );
    // Both requests were spent; only the program record is stored.
    assert_eq!(
        plan.measured,
        Some(Measured {
            schedule: None,
            requests: 2,
            program: true,
            repo_lookup: 0,
            probe: false,
        })
    );
    assert_eq!(plan.estimated_requests, None);
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.program, next.probe, next.requests), (0, 1, None));
    source.complete();
    Ok(())
}

#[test]
fn fresh_explain_measures_once_and_still_counts_the_program_refresh() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 150, vec![issue("a", 1, false, RECENT)]),
    ]);
    let fresh = ListingOptions {
        freshness: Freshness::Fresh,
        ..whole_set()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let (plan, warnings) = engine.explain_measured("stellar", &unassigned(), fresh)?;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(plan.measured.map(|spent| spent.requests), Some(2));
    // `--fresh` refetches the program record; the stored probe is not data.
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.program, next.probe, next.pages), (1, 0, Some(2)));
    assert_eq!(next.requests, Some(3));
    let (again, _) = engine.explain_measured("stellar", &unassigned(), fresh)?;
    assert_eq!(again.measured, None);
    source.complete();
    Ok(())
}

#[test]
fn explain_probe_respects_the_request_budget() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([Reply::Program]);
    let config = EngineConfig {
        max_requests: 1,
        ..EngineConfig::default()
    };
    let (plan, warnings) = Engine::new(&mut store, &source, config).explain_measured(
        "stellar",
        &unassigned(),
        whole_set(),
    )?;
    assert_eq!(
        warnings,
        ["request budget reached before the size probe; the scope was not measured"]
    );
    assert_eq!(
        plan.measured,
        Some(Measured {
            schedule: None,
            requests: 1,
            program: true,
            repo_lookup: 0,
            probe: false,
        })
    );
    assert_eq!(plan.estimated_requests, None);
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.program, next.probe, next.requests), (0, 1, None));
    assert_eq!(next.bound, Bound::Unknown);
    source.complete();
    Ok(())
}

#[test]
fn whole_set_waiting_on_another_sync_does_not_blame_the_budget() -> Result<()> {
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct HoldingSource {
        ready: Sender<()>,
        release: Receiver<()>,
    }

    impl WaveSource for HoldingSource {
        fn program(&self, _: &str) -> Result<Value> {
            Ok(json!({"id": PROGRAM}))
        }

        fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
            panic!("unexpected waves API request");
        }

        fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> Result<Page<Value>> {
            // Hold the scope lock during the probe; once the release sender
            // is dropped, later pages return at once.
            let _ = self.ready.send(());
            let _ = self.release.recv_timeout(Duration::from_secs(10));
            Ok(Page {
                data: vec![issue("synced", 1, false, RECENT)],
                total: Some(1),
                next_cursor: None,
            })
        }

        fn issue(&self, _: &str) -> Result<Option<Value>> {
            panic!("unexpected issue API request");
        }
    }

    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("whole-set-lock-{}-{unique}", std::process::id()))
        .join("cache.db");
    let (ready, entered) = channel();
    let (release, pending) = channel();
    let writer_path = path.clone();
    let holder = thread::spawn(move || -> Result<()> {
        let mut store = Store::open(writer_path)?;
        let source = HoldingSource {
            ready,
            release: pending,
        };
        let result = Engine::new(&mut store, &source, EngineConfig::default()).list(
            "stellar",
            &unassigned(),
            whole_set(),
        )?;
        assert!(!result.partial);
        assert_eq!(ids(&result), ["synced"]);
        Ok(())
    });
    entered.recv_timeout(Duration::from_secs(10))?;
    // The holder cached the program before taking the scope lock, so this run
    // makes no request at all.
    let waiting = (|| -> Result<Listing> {
        let mut store = Store::open(&path)?;
        let source = Fixture::new([]);
        let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
            "stellar",
            &unassigned(),
            whole_set(),
        )?;
        source.complete();
        Ok(listing)
    })();
    release.send(())?;
    drop(release);
    holder.join().expect("holding worker panicked")?;
    let waiting = waiting?;
    assert!(waiting.partial);
    assert!(waiting.data.is_empty());
    assert!(
        waiting
            .warnings
            .iter()
            .any(|warning| warning.contains("another process")),
        "{:?}",
        waiting.warnings
    );
    assert!(
        !waiting
            .warnings
            .iter()
            .any(|warning| warning.contains("--max-requests")),
        "{:?}",
        waiting.warnings
    );
    Ok(())
}

#[test]
fn offline_whole_set_from_a_partial_broader_listing_points_to_an_online_run() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            1,
            None,
            Some("next"),
            200,
            vec![issue("a", 4, false, RECENT)],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.list(
        "stellar",
        &Filter::default(),
        ListingOptions {
            limit: 1,
            ..ListingOptions::default()
        },
    )?;
    let listing = engine.list(
        "stellar",
        &Filter {
            has_pr: Some(false),
            ..Filter::default()
        },
        ListingOptions {
            freshness: Freshness::Offline,
            ..whole_set()
        },
    )?;
    assert!(listing.partial);
    assert_eq!(ids(&listing), ["a"]);
    let expected = "results come from a partly cached broader listing (1 of ~200 issues); an online run will sync this scope instead";
    assert!(
        listing.warnings.iter().any(|warning| warning == expected),
        "{:?}",
        listing.warnings
    );
    assert!(
        !listing
            .warnings
            .iter()
            .any(|warning| warning.contains("rerun to continue")),
        "{:?}",
        listing.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn pending_full_resync_says_it_shows_the_previous_complete_sync() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 1, false, RECENT);
    let b = issue("b", 1, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![a.clone()]),
        page(100, None, None, 2, vec![a.clone(), b]),
        // Without a total, the forced resync starts, but no page fits.
        Reply::Listing {
            limit: 1,
            cursor: None,
            search: None,
            page: Page {
                data: vec![a],
                total: None,
                next_cursor: Some("next".into()),
            },
        },
    ]);
    let filter = unassigned();
    let synced = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        whole_set(),
    )?;
    let tight = EngineConfig {
        max_requests: 1,
        ..EngineConfig::default()
    };
    let listing = Engine::new(&mut store, &source, tight).list(
        "stellar",
        &filter,
        ListingOptions {
            full: true,
            ..whole_set()
        },
    )?;
    assert!(listing.partial);
    assert_eq!(listing.as_of, synced.as_of);
    assert_eq!(ids(&listing), ["a", "b"]);
    let expected = format!(
        "a full resync of this scope is pending; showing the previous complete sync from {}",
        synced
            .as_of
            .expect("synced scope")
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    assert!(
        listing.warnings.contains(&expected),
        "{:?}",
        listing.warnings
    );
    assert!(
        !listing
            .warnings
            .iter()
            .any(|warning| warning.contains("results cover only")),
        "{:?}",
        listing.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn explain_reports_an_incremental_sync_for_a_stale_complete_scope() -> Result<()> {
    let mut store = Store::memory()?;
    let rows = vec![issue("a", 1, false, RECENT)];
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, rows.clone()),
        page(100, None, None, 1, rows),
    ]);
    let filter = unassigned();
    Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        whole_set(),
    )?;
    let stale = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let explained =
        Engine::new(&mut store, &source, stale).explain("stellar", &filter, whole_set())?;
    assert_eq!(
        (explained.cached, explained.fresh, explained.next_sync),
        (Some(true), Some(false), Some(NextSync::Incremental))
    );
    assert_eq!(explained.page_budget, None);
    assert!(serde_json::to_value(&explained)?
        .get("page_budget")
        .is_none());
    // The full sync stays one page. Refresh reads both PR partitions.
    assert_eq!(explained.estimated_requests, Some(1));
    let next = explained.next_run.expect("explain forecasts the next run");
    assert_eq!(
        (next.probe, next.pages, next.requests),
        (0, Some(2), Some(2))
    );
    assert_eq!(next.bound, Bound::AtLeast);
    source.complete();
    Ok(())
}

#[test]
fn explain_reports_result_pages_for_a_passthrough_listing() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(20, None, None, 1, vec![issue("a", 1, false, RECENT)]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let options = ListingOptions::default();
    let cold = engine.explain("stellar", &Filter::default(), options)?;
    assert_eq!(cold.mode, Mode::Passthrough);
    assert_eq!(
        (cold.cached, cold.fresh, cold.next_sync),
        (Some(false), Some(false), Some(NextSync::Pages))
    );
    assert_eq!(cold.estimated_requests, Some(1));
    assert_eq!(cold.page_budget, None);
    // The uncached program record and one result page.
    let next = cold.next_run.expect("explain forecasts the next run");
    assert_eq!(
        (next.program, next.pages, next.requests),
        (1, Some(1), Some(2))
    );
    assert_eq!(
        engine
            .explain_measured("stellar", &Filter::default(), options)?
            .0
            .measured,
        None
    );
    engine.list("stellar", &Filter::default(), options)?;
    let warm = engine.explain("stellar", &Filter::default(), options)?;
    assert_eq!(
        (warm.cached, warm.fresh, warm.next_sync),
        (Some(true), Some(true), Some(NextSync::Cached))
    );
    let next = warm.next_run.expect("explain forecasts the next run");
    assert_eq!((next.requests, next.bound), (Some(0), Bound::Exact));
    source.complete();
    Ok(())
}

#[test]
fn explain_counts_only_the_missing_pages_of_a_resumable_page_listing() -> Result<()> {
    let mut store = Store::memory()?;
    let rows = |page: usize| {
        (0..100)
            .map(|row| issue(&format!("i{page}-{row}"), 1, false, RECENT))
            .collect::<Vec<_>>()
    };
    let source = Fixture::new([
        Reply::Program,
        // Page 2 of 100-row pages reads two Wave pages and keeps the cursor.
        page(100, None, Some("c1"), 1000, rows(1)),
        page(100, Some("c1"), Some("c2"), 1000, rows(2)),
        // Page 3 then needs just the next one.
        page(100, Some("c2"), Some("c3"), 1000, rows(3)),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let at = |page| ListingOptions {
        limit: 100,
        page,
        ..ListingOptions::default()
    };
    let filter = Filter::default();
    engine.list("stellar", &filter, at(2))?;
    let plan = engine.explain("stellar", &filter, at(3))?;
    assert_eq!(plan.mode, Mode::Passthrough);
    // The cold cost of the window stays what it is.
    assert_eq!(plan.estimated_requests, Some(3));
    let next = plan.next_run.expect("explain forecasts the next run");
    assert_eq!((next.pages, next.requests), (Some(1), Some(1)));
    let before = source.queries().len();
    let listing = engine.list("stellar", &filter, at(3))?;
    assert_eq!(source.queries().len() - before, 1);
    assert_eq!(listing.data.len(), 100);
    source.complete();
    Ok(())
}

#[test]
fn unfinished_incremental_refresh_warns_and_a_full_explain_replaces_it() -> Result<()> {
    let mut store = Store::memory()?;
    let a = issue("a", 1, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![a.clone()]),
        page(100, None, None, 1, vec![a]),
        // The PR check finishes before the budget runs out.
        page(100, None, None, 0, vec![]),
        page(
            100,
            None,
            Some("more"),
            2,
            vec![issue("b", 1, false, "2026-11-24T16:05:00Z")],
        ),
    ]);
    let filter = unassigned();
    Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        whole_set(),
    )?;
    let tight = EngineConfig {
        listing_ttl: Duration::ZERO,
        max_requests: 2,
        ..EngineConfig::default()
    };
    let listing = Engine::new(&mut store, &source, tight).list("stellar", &filter, whole_set())?;
    assert!(listing.partial);
    assert_eq!(ids(&listing), ["b", "a"]);
    let expected = "the incremental refresh of this scope is unfinished, so recent changes may be missing; rerun to continue the sync";
    assert!(
        listing.warnings.iter().any(|warning| warning == expected),
        "{:?}",
        listing.warnings
    );

    let engine = Engine::new(&mut store, &source, EngineConfig::default());
    let resume = engine.explain("stellar", &filter, whole_set())?;
    assert_eq!(resume.next_sync, Some(NextSync::Resume));
    assert_eq!(resume.page_budget, None);
    let full = engine.explain(
        "stellar",
        &filter,
        ListingOptions {
            full: true,
            ..whole_set()
        },
    )?;
    assert_eq!(full.next_sync, Some(NextSync::Full));
    assert_eq!(full.estimated_requests, Some(1));
    // The program is cached, so only the probe precedes the pages.
    assert_eq!(full.page_budget, Some(49));
    source.complete();
    Ok(())
}

fn titled(id: &str, title: &str) -> Value {
    let mut row = repo_issue(id, 1);
    row["title"] = json!(title);
    row
}

#[test]
fn title_search_pages_use_confirmed_matches_and_reuse_the_nonkeyword_cursor() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            100,
            None,
            Some("two"),
            200,
            vec![titled("a", "ProposalCard")],
        ),
        page(
            100,
            Some("two"),
            Some("three"),
            200,
            vec![titled("b", "CARD reader")],
        ),
        page(100, Some("three"), None, 3, vec![titled("c", "Unrelated")]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filter = Filter {
        search: Some("card".into()),
        ..Filter::default()
    };
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let first = engine.list("stellar", &filter, options)?;
    assert_eq!(ids(&first), ["a"]);
    assert_eq!(first.total, 2);
    assert!(!first.partial);
    assert!(!first.total_exact);
    let warm = engine.explain("stellar", &filter, options)?;
    assert_eq!(warm.next_sync, Some(NextSync::Cached));
    assert_eq!(warm.local.search.as_deref(), Some("card"));
    assert!(warm.remote.search.is_none());
    assert!(warm.estimated_requests.is_none());
    let last = engine.list("stellar", &filter, ListingOptions { page: 2, ..options })?;
    assert_eq!(ids(&last), ["b"]);
    assert_eq!(last.total, 2);
    assert!(!last.partial);
    assert!(last.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn title_search_limited_by_budget_returns_only_proven_matches_then_resumes() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(
            100,
            None,
            Some("two"),
            30,
            vec![titled("a", "XDR"), titled("b", "Other")],
        ),
        page(100, Some("two"), None, 3, vec![titled("c", "Other")]),
    ]);
    let filter = Filter {
        search: Some("xdr".into()),
        ..Filter::default()
    };
    let options = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let limited = Engine::new(&mut store, &source, tight).list("stellar", &filter, options)?;
    assert_eq!(ids(&limited), ["a"]);
    assert_eq!(limited.total, 1);
    assert!(limited.partial);
    assert!(!limited.total_exact);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let offline = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            freshness: Freshness::Offline,
            ..options
        },
    )?;
    assert_eq!(offline.total, 1);
    assert!(offline.partial);
    assert!(!offline.total_exact);
    assert!(offline
        .warnings
        .iter()
        .any(|warning| warning.contains("rerun online")));
    let resumed = engine.list("stellar", &filter, options)?;
    assert_eq!(ids(&resumed), ["a"]);
    assert_eq!(resumed.total, 1);
    assert!(!resumed.partial);
    assert!(resumed.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn title_search_repo_pages_scan_the_repo_even_for_infixes() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 2, 0)],
        ),
        page(1, None, None, 2, vec![titled("a", "Other")]),
        page(
            100,
            None,
            None,
            2,
            vec![titled("a", "Other"), titled("b", "ProposalCard")],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filter = Filter {
        repos: vec![REPO.into()],
        search: Some("card".into()),
        ..Filter::default()
    };
    let listed = engine.list("stellar", &filter, ListingOptions::default())?;
    assert_eq!(ids(&listed), ["b"]);
    assert_eq!(listed.total, 1);
    assert!(!listed.partial);
    assert!(listed.total_exact);
    assert_eq!(source.repo_ids(), vec![Some(REPO_UUID.to_owned()); 2]);
    source.complete();
    Ok(())
}

#[test]
fn title_search_whole_program_supplies_complete_repository_matches() -> Result<()> {
    let mut store = Store::memory()?;
    let rows = vec![titled("a", "Address"), titled("b", "Other")];
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![rows[0].clone()]),
        page(100, None, None, 2, rows),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let filter = Filter {
        search: Some("add".into()),
        ..Filter::default()
    };
    let listed = engine.list("stellar", &filter, whole_set())?;
    assert_eq!(ids(&listed), ["a"]);
    let narrowed = engine.list(
        "stellar",
        &Filter {
            repos: vec![REPO.into()],
            ..filter
        },
        whole_set(),
    )?;
    assert_eq!(ids(&narrowed), ["a"]);
    assert!(!narrowed.partial);
    assert!(narrowed.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn title_search_resolves_a_small_repo_while_the_program_scan_is_unfinished() -> Result<()> {
    let mut store = Store::memory()?;
    let row = titled("a", "ProposalCard");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![row.clone()]),
        page(100, None, None, 1, vec![row.clone()]),
        // The refreshed program scan runs out of budget before reaching this repo.
        page(1, None, None, 100, vec![]),
        page(100, None, Some("rest-of-program"), 100, vec![]),
        page(1, None, None, 1, vec![row.clone()]),
        page(100, None, None, 1, vec![row]),
    ]);
    let filter = Filter {
        search: Some("card".into()),
        ..Filter::default()
    };
    Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        whole_set(),
    )?;
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let partial = Engine::new(&mut store, &source, tight.clone()).list(
        "stellar",
        &filter,
        ListingOptions {
            full: true,
            ..whole_set()
        },
    )?;
    assert!(partial.partial);
    assert!(!partial.total_exact);

    let repo = Filter {
        repos: vec![REPO.into()],
        ..filter
    };
    let mut engine = Engine::new(&mut store, &source, tight);
    let offline = engine.list(
        "stellar",
        &repo,
        ListingOptions {
            freshness: Freshness::Offline,
            ..whole_set()
        },
    )?;
    assert!(offline.partial);
    assert!(!offline.total_exact);
    let plan = engine.explain("stellar", &repo, whole_set())?;
    assert_eq!(plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    assert_eq!(plan.next_sync, Some(NextSync::Full));
    let result = engine.list("stellar", &repo, whole_set())?;
    assert_eq!(ids(&result), ["a"]);
    assert!(result.total_exact);
    assert!(!result.partial);
    assert_eq!(result.plan.remote.repo_id.as_deref(), Some(REPO_UUID));
    source.complete();
    Ok(())
}

#[test]
fn title_search_uses_a_complete_listing_over_a_short_prefix() -> Result<()> {
    let mut store = Store::memory()?;
    let other = titled("a", "Other");
    let matching = titled("b", "ProposalCard");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, Some("more"), 2, vec![other.clone()]),
        page(1, None, None, 2, vec![other.clone()]),
        page(100, None, None, 2, vec![other, matching]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let plain = Filter::default();
    engine.list(
        "stellar",
        &plain,
        ListingOptions {
            limit: 1,
            ..ListingOptions::default()
        },
    )?;
    let full = engine.list("stellar", &plain, whole_set())?;
    let filter = Filter {
        search: Some("card".into()),
        ..plain
    };
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..ListingOptions::default()
    };
    let result = engine.list("stellar", &filter, offline)?;
    assert_eq!(ids(&result), ["b"]);
    assert_eq!(result.as_of, full.as_of);
    assert!(result.total_exact);
    assert!(!result.partial);
    let plan = engine.explain("stellar", &filter, offline)?;
    assert_eq!(plan.cached, Some(true));
    assert_eq!(plan.next_sync, Some(NextSync::Cached));
    let online = engine.list("stellar", &filter, ListingOptions::default())?;
    assert_eq!(ids(&online), ["b"]);
    assert!(online.total_exact);
    assert!(!online.partial);
    source.complete();
    Ok(())
}

#[test]
fn title_search_offline_keeps_newer_progress_over_an_expired_complete_snapshot() -> Result<()> {
    let mut store = Store::memory()?;
    let row = titled("a", "ProposalCard");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![row.clone()]),
        page(100, None, None, 1, vec![row]),
        page(1, None, Some("more"), 2, vec![titled("b", "Other")]),
    ]);
    let config = EngineConfig {
        listing_ttl: Duration::ZERO,
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(&mut store, &source, config);
    let plain = Filter::default();
    engine.list("stellar", &plain, whole_set())?;
    let prefix = engine.list(
        "stellar",
        &plain,
        ListingOptions {
            limit: 1,
            ..ListingOptions::default()
        },
    )?;
    let filter = Filter {
        search: Some("card".into()),
        ..plain
    };
    let result = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            freshness: Freshness::Offline,
            ..ListingOptions::default()
        },
    )?;
    assert_eq!(result.as_of, prefix.as_of);
    assert!(result.data.is_empty());
    assert!(result.partial);
    assert!(!result.total_exact);
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("stale")));
    source.complete();
    Ok(())
}

#[test]
fn title_search_second_page_keeps_matches_from_a_newer_refresh() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 0, vec![]),
        Reply::Program,
        page(
            100,
            None,
            Some("more"),
            3,
            vec![titled("a", "Card reader"), titled("b", "ProposalCard")],
        ),
        page(100, Some("more"), None, 3, vec![titled("c", "Other")]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let full = engine.list("stellar", &Filter::default(), whole_set())?;
    let filter = Filter {
        search: Some("card".into()),
        ..Filter::default()
    };
    let first = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            limit: 1,
            freshness: Freshness::Fresh,
            ..ListingOptions::default()
        },
    )?;
    assert_eq!(ids(&first), ["a"]);
    assert_eq!(first.total, 2);
    assert!(first.as_of > full.as_of);
    let second = ListingOptions {
        limit: 1,
        page: 2,
        ..ListingOptions::default()
    };
    let offline = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            freshness: Freshness::Offline,
            ..second
        },
    )?;
    let plan = engine.explain("stellar", &filter, second)?;
    let online = engine.list("stellar", &filter, second)?;
    assert_eq!((ids(&offline), ids(&online)), (vec!["b"], vec!["b"]));
    assert!(!offline.total_exact);
    assert!(online.total_exact);
    assert_eq!(plan.next_sync, Some(NextSync::Pages));
    source.complete();
    Ok(())
}

#[test]
fn title_search_keeps_rows_seen_while_a_complete_scan_was_in_flight() -> Result<()> {
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!(
            "overlapping-search-{}-{unique}",
            std::process::id()
        ))
        .join("cache.db");
    let mut store = Store::open(&path)?;
    let mut prefix_writer = Store::open(&path)?;
    let one = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let source = Fixture::new([
        Reply::Program,
        page(1, None, Some("second"), 3, vec![titled("a", "Other")]),
        page(1, None, None, 2, vec![titled("a", "Other")]),
        Reply::BeforeListing(Box::new(move || {
            // Page two of the older prefix observes a match after the full
            // scan's first data request has already reached the server.
            let source = Fixture::new([page(
                1,
                Some("second"),
                Some("third"),
                3,
                vec![titled("b", "New card")],
            )]);
            let prefix = Engine::new(&mut prefix_writer, &source, EngineConfig::default()).list(
                "stellar",
                &Filter::default(),
                ListingOptions { page: 2, ..one },
            )?;
            assert_eq!(ids(&prefix), ["b"]);
            source.complete();
            Ok(())
        })),
        page(100, None, Some("finish"), 2, vec![titled("a", "Other")]),
        page(100, Some("finish"), None, 2, vec![titled("c", "Other")]),
        page(100, Some("third"), None, 3, vec![titled("c", "Other")]),
    ]);
    Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &Filter::default(),
        one,
    )?;
    let paused = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 2,
            ..EngineConfig::default()
        },
    )
    .list("stellar", &Filter::default(), whole_set())?;
    assert!(paused.partial);
    drop(store);

    let mut store = Store::open(&path)?;
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let full = engine.list("stellar", &Filter::default(), whole_set())?;
    assert!(!full.partial);
    let search = Filter {
        search: Some("card".into()),
        ..Filter::default()
    };
    let offline = engine.list(
        "stellar",
        &search,
        ListingOptions {
            freshness: Freshness::Offline,
            ..one
        },
    )?;
    assert_eq!(ids(&offline), ["b"]);
    assert!(!offline.total_exact);
    assert_eq!(
        engine.explain("stellar", &search, one)?.next_sync,
        Some(NextSync::Pages)
    );
    let online = engine.list("stellar", &search, one)?;
    assert_eq!(ids(&online), ["b"]);
    assert!(online.total_exact);
    source.complete();
    Ok(())
}

#[test]
fn offline_title_search_keeps_a_match_from_a_compatible_prefix() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 2, vec![titled("a", "Other")]),
        page(100, None, Some("finish"), 2, vec![titled("a", "Other")]),
        page(1, None, Some("more"), 3, vec![titled("b", "New card")]),
        page(100, Some("finish"), None, 2, vec![titled("c", "Other")]),
    ]);
    let broad = Filter {
        state: None,
        ..Filter::default()
    };
    let paused = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 3,
            ..EngineConfig::default()
        },
    )
    .list("stellar", &broad, whole_set())?;
    assert!(paused.partial);
    let one = ListingOptions {
        limit: 1,
        ..ListingOptions::default()
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.list("stellar", &broad, one)?;
    let narrow = Filter {
        search: Some("card".into()),
        ..Filter::default()
    };
    let offline = ListingOptions {
        freshness: Freshness::Offline,
        ..one
    };
    let first = engine.list("stellar", &narrow, offline)?;
    assert_eq!(ids(&first), ["b"]);
    assert!(!first.total_exact);
    let full = engine.list("stellar", &broad, whole_set())?;
    assert!(!full.partial);
    let second = engine.list("stellar", &narrow, offline)?;
    assert_eq!(ids(&second), ["b"]);
    assert!(!second.total_exact);
    // The online planner also recognizes this direct unassigned superset.
    let unassigned = Filter {
        state: None,
        assigned: Some(false),
        ..narrow
    };
    let result = engine.list("stellar", &unassigned, offline)?;
    assert_eq!(ids(&result), ["b"]);
    assert!(!result.total_exact);
    let plan = engine.explain("stellar", &unassigned, offline)?;
    assert_eq!(plan.cached, Some(true));
    assert_eq!(plan.next_sync, Some(NextSync::Cached));
    source.complete();
    Ok(())
}

/// A Wave issue listing reply with no cursor.
fn last_page(
    limit: u32,
    search: Option<&'static str>,
    total: Option<u64>,
    data: Vec<Value>,
) -> Reply {
    Reply::Listing {
        limit,
        cursor: None,
        search,
        page: Page {
            data,
            total,
            next_cursor: None,
        },
    }
}

/// Caches `uuid` as the UUID of [`REPO`] through a `--repo` listing
/// that shows one of its issues, `#8`.
fn cache_repo_uuid(store: &mut Store, uuid: &'static str) -> Result<()> {
    let mut row = issue("eight", 1, false, RECENT);
    row["gitHubIssueNumber"] = json!(8);
    row["repo"]["id"] = json!(uuid);
    let source = Fixture::new([
        Reply::Program,
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, uuid, 1, 0)],
        ),
        page(20, None, None, 1, vec![row]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    Engine::new(store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    source.complete();
    Ok(())
}

/// Caches an issue of [`REPO`] under `uuid` as Wave served it two days ago.
fn cache_old_issue(store: &mut Store, uuid: &str) -> Result<()> {
    let mut old = issue("old", 1, false, RECENT);
    old["repo"]["id"] = json!(uuid);
    store.upsert_issue(&old, Utc::now() - TimeDelta::days(2))
}

#[test]
fn a_uuid_copied_from_an_old_cached_issue_is_not_taken_as_confirmed() -> Result<()> {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("copied-uuid-{}-{unique}", std::process::id()))
        .join("cache.db");
    let mut store = Store::open(&path)?;
    // Wave has since re-registered the repository under REPO_UUID. Only
    // the old issue remembers the old UUID (its repository row was pruned),
    // so the `--repo` lookup copies it from there.
    cache_old_issue(&mut store, "old-id")?;
    rusqlite::Connection::open(&path)?.execute("DELETE FROM repos", [])?;
    let source = Fixture::new([
        Reply::Program,
        page(20, None, None, 0, Vec::new()),
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 1, 0)],
        ),
        page(20, None, None, 1, vec![repo_issue("a", 5)]),
    ]);
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    // Within the listing TTL of the copy, the old UUID is still rechecked.
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert_eq!(ids(&listing), ["a"], "{:?}", listing.warnings);
    assert_eq!(
        source.repo_ids(),
        [Some("old-id".to_owned()), Some(REPO_UUID.to_owned())]
    );
    source.complete();
    Ok(())
}

#[test]
fn a_recheck_that_a_failed_request_cut_short_is_repeated() -> Result<()> {
    let mut store = Store::memory()?;
    cache_old_issue(&mut store, "stale-id")?;
    let filter = Filter {
        repos: vec![REPO.into()],
        ..Filter::default()
    };
    let failed_recheck = || {
        [
            repos_reply(Some(REPO), 1, 100, false, vec![]),
            // Wave's issue search for the repository's name fails.
            Reply::BeforeListing(Box::new(|| anyhow::bail!("HTTP 500 from Wave API"))),
            page(100, None, None, 1, vec![other_repo_issue("x")]),
        ]
    };
    let mut first = vec![Reply::Program, page(20, None, None, 0, Vec::new())];
    first.extend(failed_recheck());
    let source = Fixture::new(first);
    let listing = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert!(listing.partial, "{:?}", listing.warnings);
    source.complete();

    // The cached listing is served, but the recheck was never settled, so
    // it runs again and the result stays partial.
    let source = Fixture::new(failed_recheck());
    let again = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &filter,
        ListingOptions::default(),
    )?;
    assert!(again.partial && !again.total_exact, "{:?}", again.warnings);
    assert!(
        again
            .warnings
            .iter()
            .any(|warning| warning.contains("could not be rechecked")),
        "{:?}",
        again.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn issue_show_under_a_stale_repo_uuid_relists_under_the_current_one() -> Result<()> {
    let mut store = Store::memory()?;
    cache_repo_uuid(&mut store, "stale-id")?;
    let source = Fixture::new([
        Reply::Title("Issue title".into()),
        last_page(20, Some("Issue title"), Some(0), Vec::new()),
        // The stale UUID selects nothing, which proves nothing.
        last_page(100, None, Some(0), Vec::new()),
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, REPO_UUID, 1, 0)],
        ),
        last_page(100, None, Some(1), vec![repo_issue("seven", 1)]),
    ]);
    let found = Engine::new(&mut store, &source, recheck_config()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert_eq!(
        found.data.as_ref().map(|issue| &issue["id"]),
        Some(&json!("seven"))
    );
    assert!(!found.partial, "{:?}", found.warnings);
    assert_eq!(
        source.repo_ids(),
        [
            Some("stale-id".to_owned()),
            Some("stale-id".to_owned()),
            Some(REPO_UUID.to_owned())
        ]
    );
    source.complete();
    Ok(())
}

#[test]
fn issue_show_under_a_reconfirmed_repo_uuid_settles_an_absence() -> Result<()> {
    let mut store = Store::memory()?;
    cache_repo_uuid(&mut store, "stale-id")?;
    let source = Fixture::new([
        Reply::Title("Issue title".into()),
        last_page(20, Some("Issue title"), Some(0), Vec::new()),
        // A complete listing under the UUID, without the issue.
        last_page(100, None, Some(0), Vec::new()),
        // The repository search still names the same UUID: the listing
        // above is all of the repository's Wave issues, so no program-wide
        // page is read.
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, "stale-id", 1, 0)],
        ),
    ]);
    let lookup = Engine::new(&mut store, &source, recheck_config()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert!(lookup.data.is_none());
    assert!(!lookup.partial, "{:?}", lookup.warnings);
    assert!(
        lookup
            .warnings
            .iter()
            .all(|warning| !warning.starts_with("could not complete lookup")),
        "{:?}",
        lookup.warnings
    );
    assert_eq!(
        source.repo_ids(),
        [Some("stale-id".to_owned()), Some("stale-id".to_owned())]
    );
    source.complete();
    Ok(())
}

#[test]
fn issue_show_under_a_uuid_confirmed_within_the_listing_ttl_settles_an_absence() -> Result<()> {
    let mut store = Store::memory()?;
    cache_repo_uuid(&mut store, REPO_UUID)?;
    let source = Fixture::new([
        Reply::Title("Issue title".into()),
        last_page(20, Some("Issue title"), Some(0), Vec::new()),
        // Complete, and the UUID was learned just now: no recheck, and no
        // program-wide page.
        last_page(100, None, Some(0), Vec::new()),
    ]);
    let lookup = Engine::new(&mut store, &source, EngineConfig::default()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert!(lookup.data.is_none());
    assert!(!lookup.partial, "{:?}", lookup.warnings);
    source.complete();
    Ok(())
}

#[test]
fn issue_show_under_an_incomplete_listing_of_a_reconfirmed_uuid_is_not_absent() -> Result<()> {
    let mut store = Store::memory()?;
    cache_repo_uuid(&mut store, "stale-id")?;
    let source = Fixture::new([
        Reply::Title("Issue title".into()),
        last_page(20, Some("Issue title"), Some(0), Vec::new()),
        // Wave counts an issue under the UUID that its pages never show.
        last_page(100, None, Some(1), Vec::new()),
        repos_reply(
            Some(REPO),
            1,
            100,
            false,
            vec![repo_record(REPO, "stale-id", 1, 0)],
        ),
        page(100, None, Some("more"), 500, vec![other_repo_issue("x")]),
    ]);
    let lookup = Engine::new(&mut store, &source, recheck_config()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert!(lookup.data.is_none());
    assert!(lookup.partial);
    assert!(
        lookup
            .warnings
            .iter()
            .any(|warning| warning.starts_with("could not complete lookup for owner/repo#7")),
        "{:?}",
        lookup.warnings
    );
    source.complete();
    Ok(())
}

#[test]
fn issue_show_under_an_unconfirmed_repo_uuid_is_partial_not_absent() -> Result<()> {
    let mut store = Store::memory()?;
    cache_repo_uuid(&mut store, "stale-id")?;
    let source = Fixture::new([
        Reply::Title("Issue title".into()),
        last_page(20, Some("Issue title"), Some(0), Vec::new()),
        last_page(100, None, Some(0), Vec::new()),
        // Neither the repository search nor Wave's issues confirm the
        // UUID, and the first page of the whole program is not all of it.
        repos_reply(Some(REPO), 1, 100, false, vec![]),
        search_page("repo", 0, vec![]),
        page(100, None, Some("more"), 500, vec![other_repo_issue("x")]),
        page(100, None, Some("more"), 500, vec![other_repo_issue("x")]),
    ]);
    let lookup = Engine::new(&mut store, &source, recheck_config()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert!(lookup.data.is_none());
    assert!(lookup.partial);
    assert!(
        lookup
            .warnings
            .iter()
            .any(|warning| warning.starts_with("could not complete lookup for owner/repo#7")),
        "{:?}",
        lookup.warnings
    );
    assert_eq!(
        source.repo_ids(),
        [
            Some("stale-id".to_owned()),
            Some("stale-id".to_owned()),
            None,
            None,
            None
        ]
    );
    source.complete();
    Ok(())
}

#[test]
fn issue_show_finds_an_issue_whose_cached_uuid_wave_no_longer_has() -> Result<()> {
    let mut store = Store::memory()?;
    store.upsert_issue(
        &issue("old-uuid", 1, false, RECENT),
        Utc::now() - TimeDelta::hours(1),
    )?;
    let source = Fixture::new([
        Reply::Program,
        Reply::Issue(None),
        Reply::Title("Issue title".into()),
        last_page(
            20,
            Some("Issue title"),
            Some(1),
            vec![issue("new-uuid", 1, false, RECENT)],
        ),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.program("stellar", Freshness::Default)?;
    let found = engine.issue("owner/repo#7", Freshness::Default, "stellar")?;
    assert_eq!(
        found.data.as_ref().map(|issue| &issue["id"]),
        Some(&json!("new-uuid"))
    );
    assert!(!found.partial);
    // The cache now answers with the issue Wave still has.
    let cached = engine.issue("owner/repo#7", Freshness::Offline, "stellar")?;
    assert_eq!(
        cached.data.as_ref().map(|issue| &issue["id"]),
        Some(&json!("new-uuid"))
    );
    source.complete();
    Ok(())
}

#[test]
fn issue_show_rejects_a_refreshed_uuid_that_changed_identity() -> Result<()> {
    let row = issue("known-id", 1, false, RECENT);
    for (field, value) in [
        ("waveProgramId", json!("another-program")),
        ("repo", json!({"gitHubRepoFullName": "other/repo"})),
        ("gitHubIssueNumber", json!(8)),
        ("gitHubIssueNumber", Value::Null),
    ] {
        let mut store = Store::memory()?;
        store.upsert_issue(&row, Utc::now())?;
        let mut changed = row.clone();
        changed[field] = value;
        let source = Fixture::new([Reply::Program, Reply::Issue(Some(changed))]);
        let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
        engine.program("stellar", Freshness::Default)?;
        let result = engine.issue("owner/repo#7", Freshness::Fresh, "stellar");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("does not match owner/repo#7"));
        source.complete();
    }
    Ok(())
}

#[test]
fn issue_show_uses_a_plain_fragment_only_after_a_program_page_miss() -> Result<()> {
    let mut store = Store::memory()?;
    let expected = issue("seven", 1, false, RECENT);
    let source = Fixture::new([
        Reply::Program,
        Reply::Title("fix: rebuild documentation indexes!".into()),
        last_page(
            20,
            Some("fix: rebuild documentation indexes!"),
            Some(0),
            Vec::new(),
        ),
        page(100, None, Some("more"), 500, vec![other_repo_issue("x")]),
        last_page(
            100,
            Some("documentation indexes"),
            Some(1),
            vec![expected.clone()],
        ),
    ]);
    let result = Engine::new(&mut store, &source, EngineConfig::default()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert_eq!(result.data, Some(expected));
    assert!(!result.partial);
    source.complete();
    Ok(())
}

#[test]
fn issue_show_without_waves_count_never_claims_not_found() -> Result<()> {
    let mut store = Store::memory()?;
    let source = Fixture::new([
        Reply::Program,
        Reply::Title("Issue title".into()),
        last_page(20, Some("Issue title"), None, Vec::new()),
        last_page(100, None, None, vec![other_repo_issue("x")]),
    ]);
    let lookup = Engine::new(&mut store, &source, EngineConfig::default()).issue(
        "owner/repo#7",
        Freshness::Default,
        "stellar",
    )?;
    assert!(lookup.data.is_none());
    assert!(lookup.partial);
    source.complete();
    Ok(())
}

#[test]
fn an_absence_inferred_from_a_listing_leaves_the_cached_uuid_alone() -> Result<()> {
    let mut store = Store::memory()?;
    cache_repo_uuid(&mut store, REPO_UUID)?;
    let old = issue("old-uuid", 1, false, RECENT);
    store.upsert_issue(&old, Utc::now() - TimeDelta::hours(1))?;
    let mut eight = repo_issue("eight", 1);
    eight["gitHubIssueNumber"] = json!(8);
    let source = Fixture::new([Reply::Program, last_page(100, None, Some(1), vec![eight])]);
    let references = [(REPO.to_owned(), 7)];
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let fresh = engine.issues_by_github("stellar", &references, Freshness::Fresh)?;
    assert_eq!(fresh.results[0], (WaveLookup::NotInWave, None));
    // The newer absence answers later lookups without a request.
    let again = engine.issues_by_github("stellar", &references, Freshness::Default)?;
    assert_eq!(again.results[0], (WaveLookup::NotInWave, None));
    source.complete();
    // Wave was never asked about the cached UUID, so it is not marked gone.
    assert_eq!(
        store.cached_issue("old-uuid")?.map(|cached| cached.data),
        Some(old)
    );
    Ok(())
}

#[test]
fn an_application_departure_is_removed_before_a_resumed_pr_partition() -> Result<()> {
    let mut store = Store::memory()?;
    let row = issue("a", 5, false, "2026-01-01T00:00:00Z");
    let mut applied = row.clone();
    applied["updatedAt"] = json!("2026-01-01T01:00:00Z");
    // An application that is no longer pending may be visible only through
    // Wave's hasApplications partition.
    let source = Fixture::new([
        Reply::Program,
        page(1, None, None, 1, vec![row.clone()]),
        page(100, None, None, 1, vec![row]),
        Reply::Program,
        page(100, None, None, 1, vec![applied]),
        page(100, None, None, 0, vec![]),
        page(100, None, None, 0, vec![]),
    ]);
    let filter = Filter {
        never_applied: Some(true),
        has_pr: Some(false),
        ..Filter::default()
    };
    let all = ListingOptions {
        all: true,
        ..Default::default()
    };
    let first =
        Engine::new(&mut store, &source, EngineConfig::default()).list("stellar", &filter, all)?;
    assert_eq!(ids(&first), ["a"]);
    let short = EngineConfig {
        max_requests: 2,
        ..Default::default()
    };
    let interrupted = Engine::new(&mut store, &source, short).list(
        "stellar",
        &filter,
        ListingOptions {
            freshness: Freshness::Fresh,
            ..all
        },
    )?;
    assert!(interrupted.partial);
    let resumed =
        Engine::new(&mut store, &source, EngineConfig::default()).list("stellar", &filter, all)?;
    assert!(resumed.data.is_empty() && resumed.total_exact && !resumed.partial);
    let sent: Vec<_> = source
        .queries()
        .iter()
        .map(|q| (q.has_applications, q.has_pr))
        .collect();
    assert_eq!(
        &sent[2..],
        &[
            (Some(true), None),
            (Some(false), Some(true)),
            (Some(false), Some(false))
        ]
    );
    source.complete();
    Ok(())
}

#[test]
fn catalogue_name_finds_available_rows_with_the_previous_name() -> Result<()> {
    let mut store = Store::memory()?;
    let row = available_issue("a", "owner/previous", Some(REPO_UUID), 50);
    let source = Fixture::new([
        Reply::Program,
        catalogue_page(None, 1, 1, false, vec![repo_record(REPO, REPO_UUID, 1, 0)]),
        page(1, None, None, 1, vec![row.clone()]),
        page(100, None, None, 1, vec![row]),
    ]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let ranked = engine.ranked_repos("stellar", &ranked_by(RepoOrder::Available))?;
    assert_eq!(ranked.data[0][AVAILABLE_FIELD]["issues"], 1);
    let mut filter = available_filter();
    filter.repos = vec![REPO.into()];
    let offline = engine.list(
        "stellar",
        &filter,
        ListingOptions {
            all: true,
            freshness: Freshness::Offline,
            ..Default::default()
        },
    )?;
    assert_eq!(ids(&offline), ["a"]);
    assert!(!offline.partial);
    source.complete();
    Ok(())
}

#[test]
fn mixed_case_issue_uuid_reuses_the_existing_cache_key() -> Result<()> {
    let mut store = Store::memory()?;
    let id = "12fd5c8a-7fbe-4875-988e-6486ac9d7848";
    let upper = id.to_uppercase();
    let source = Fixture::new([Reply::Issue(Some(json!({"id":upper}))), Reply::Issue(None)]);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    for (reference, mode) in [
        (id, Freshness::Fresh),
        (id, Freshness::Default),
        (&upper, Freshness::Offline),
    ] {
        let result = engine.issue(reference, mode, "stellar")?;
        assert_eq!(result.data.unwrap()["id"], upper);
        assert!(!result.partial);
    }
    assert!(engine
        .issue(id, Freshness::Fresh, "stellar")?
        .data
        .is_none());
    assert!(engine
        .issue(&upper, Freshness::Offline, "stellar")?
        .data
        .is_none());
    source.complete();
    Ok(())
}

#[test]
fn passthrough_fills_its_window_when_a_cached_uuid_changes_spelling() -> Result<()> {
    // A strict cap must fill the page. A spare request must remain unused.
    for max_requests in [2, 3] {
        let mut store = Store::memory()?;
        let id = "12fd5c8a-7fbe-4875-988e-6486ac9d7848";
        store.upsert_issue(&titled(&id.to_uppercase(), "old title"), Utc::now())?;
        let source = Fixture::new([
            Reply::Program,
            page(1, None, Some("two"), 2, vec![titled(id, "new title")]),
        ]);
        let config = EngineConfig {
            max_requests,
            ..Default::default()
        };
        let listed = Engine::new(&mut store, &source, config).list(
            "stellar",
            &Filter::default(),
            ListingOptions {
                limit: 1,
                ..Default::default()
            },
        )?;
        assert_eq!(ids(&listed), [id]);
        assert_eq!(source.queries().len(), 1);
        assert!(!listed.partial, "{:?}", listed.warnings);
        source.complete();
    }
    Ok(())
}

#[test]
fn passthrough_removes_old_uuid_matches_without_folding_opaque_ids() -> Result<()> {
    let mut store = Store::memory()?;
    let id = "12fd5c8a-7fbe-4875-988e-6486ac9d7848";
    let source = Fixture::new([
        Reply::Program,
        page(
            100,
            None,
            Some("two"),
            20,
            vec![
                titled(&id.to_uppercase(), "needle"),
                titled("abc", "needle"),
            ],
        ),
        page(
            100,
            Some("two"),
            Some("three"),
            20,
            vec![titled(id, "other"), titled("ABC", "needle")],
        ),
        page(
            100,
            Some("three"),
            Some("four"),
            20,
            vec![titled("z", "needle")],
        ),
    ]);
    let config = EngineConfig {
        max_requests: 4,
        ..Default::default()
    };
    let listed = Engine::new(&mut store, &source, config).list(
        "stellar",
        &Filter {
            search: Some("needle".into()),
            ..Default::default()
        },
        ListingOptions {
            limit: 2,
            ..Default::default()
        },
    )?;
    assert_eq!(ids(&listed), ["abc", "ABC"]);
    assert_eq!(listed.total, 3);
    assert!(!listed.partial, "{:?}", listed.warnings);
    assert_eq!(source.queries().len(), 3);
    source.complete();
    Ok(())
}

#[test]
fn a_repeated_uuid_with_different_case_cannot_complete_a_short_full_sync() -> Result<()> {
    let mut store = Store::memory()?;
    let id = "12fd5c8a-7fbe-4875-988e-6486ac9d7848";
    let upper = titled(&id.to_uppercase(), "old title");
    let source = Fixture::new([
        Reply::Program,
        page(1, None, Some("probe"), 3, vec![upper.clone()]),
        page(100, None, Some("last"), 3, vec![upper]),
        page(
            100,
            Some("last"),
            None,
            3,
            vec![titled(id, "new title"), titled("other", "other")],
        ),
    ]);
    let listed = Engine::new(&mut store, &source, EngineConfig::default()).list(
        "stellar",
        &Filter::default(),
        ListingOptions {
            all: true,
            ..Default::default()
        },
    )?;
    assert_eq!(listed.data.len(), 2);
    assert!(
        listed.partial && !listed.total_exact,
        "{:?}",
        listed.warnings
    );
    assert!(listed.warnings.iter().any(|w| w.contains("listed 2")));
    source.complete();
    Ok(())
}
