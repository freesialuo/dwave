//! `Engine::list` with one `--repo` that Wave's fuzzy repository search
//! misses, end to end through `HttpWaveSource` and the `Gateway` with a
//! fake transport. The transport answers by URL path and query, never by
//! request order, so the tests do not depend on how the engine looks the
//! repository up. No test reaches the network.
//!
//! The repository in question is `org/hidden` (UUID `hidden-id`). Wave's
//! repository search never lists it; whether it can be found another way
//! (a cached issue, Wave's issue search, the program's issue pages) and
//! whether the program's repository catalogue is complete differ per test.

use anyhow::Result;
use chrono::Utc;
use reqwest::header::HeaderMap;
use reqwest::Url;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wave_core::engine::{Engine, EngineConfig, Freshness, Listing, ListingOptions, RepoOptions};
use wave_core::filter::Filter;
use wave_core::gateway::{
    Gateway, GetRequest, HostPolicy, HttpResponse, HttpTransport, TransportError,
};
use wave_core::source::HttpWaveSource;
use wave_core::store::Store;

const PROGRAM_ID: &str = "program-id";
const TARGET: &str = "org/hidden";
const TARGET_ID: &str = "hidden-id";
/// Wave's definite refusal; only a complete catalogue may justify it.
const ABSENT: &str = "not in the Wave program";
/// Repository-listing page size the fake uses whatever `limit` asks for,
/// so a catalogue of a few repositories still spans several pages.
const REPO_PAGE: usize = 2;

/// A made-up Wave program.
#[derive(Clone, Default)]
struct World {
    /// Every Wave issue of the program, in the order Wave pages them.
    issues: Vec<Value>,
    /// What Wave's repository listing knows: `(name, uuid)`. The listing
    /// never includes `org/hidden`.
    catalogue: Vec<(String, String)>,
    /// Repositories the listing counts but never returns, so the
    /// catalogue is short of its own total (incomplete).
    catalogue_unlisted: u64,
    /// Repositories whose issues Wave's issue search never returns.
    issue_search_blind: Vec<String>,
}

impl World {
    fn issues_of(&self, repo: &str) -> Vec<Value> {
        self.issues
            .iter()
            .filter(|issue| issue["repo"]["gitHubRepoFullName"] == repo)
            .cloned()
            .collect()
    }
}

fn issue(repo: &str, repo_id: &str, number: u64) -> Value {
    json!({
        "id": format!("{repo_id}-{number}"),
        "waveProgramId": PROGRAM_ID,
        "title": format!("Issue {number}"),
        "state": "open",
        "points": 100,
        "pendingApplicationsCount": 0,
        "assignedApplicant": null,
        "prLink": null,
        "gitHubIssueNumber": number,
        "repo": { "id": repo_id, "gitHubRepoFullName": repo },
        "createdAt": "2026-11-01T00:00:00Z",
        "updatedAt": "2026-12-01T00:00:00Z",
    })
}

fn fillers(repo: &str, repo_id: &str, count: u64) -> Vec<Value> {
    (1..=count)
        .map(|number| issue(repo, repo_id, 1000 + number))
        .collect()
}

/// Fuzzy tokens of a search string, as a loose stand-in for Wave's search.
fn tokens(search: &str) -> Vec<String> {
    search
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| token.len() >= 3)
        .map(str::to_owned)
        .collect()
}

#[derive(Clone)]
struct FakeWave {
    world: Arc<World>,
    requests: Arc<Mutex<Vec<Url>>>,
}

impl FakeWave {
    fn new(world: World) -> Self {
        Self {
            world: Arc::new(world),
            requests: Arc::default(),
        }
    }

    fn requests(&self) -> Vec<Url> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn query(url: &Url) -> HashMap<String, String> {
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    /// `GET /api/issues`: filtered by `repoId`, `state` and `search`,
    /// paged by an offset cursor.
    fn issues(&self, url: &Url) -> Value {
        let query = Self::query(url);
        assert_eq!(
            query.get("waveProgramId").map(String::as_str),
            Some(PROGRAM_ID)
        );
        let limit: usize = query["limit"].parse().unwrap();
        let offset: usize = query
            .get("cursor")
            .map_or(0, |cursor| cursor.parse().unwrap());
        let matches: Vec<Value> = self
            .world
            .issues
            .iter()
            .filter(|issue| {
                query
                    .get("repoId")
                    .is_none_or(|id| issue["repo"]["id"] == id.as_str())
            })
            .filter(|issue| {
                query
                    .get("state")
                    .is_none_or(|state| issue["state"] == state.as_str())
            })
            .filter(|issue| {
                let Some(search) = query.get("search") else {
                    return true;
                };
                let repo = issue["repo"]["gitHubRepoFullName"].as_str().unwrap();
                if self
                    .world
                    .issue_search_blind
                    .iter()
                    .any(|blind| blind == repo)
                {
                    return false;
                }
                let haystack =
                    format!("{} {repo}", issue["title"].as_str().unwrap()).to_ascii_lowercase();
                tokens(search).iter().any(|token| haystack.contains(token))
            })
            .cloned()
            .collect();
        let end = (offset + limit).min(matches.len());
        let has_next = end < matches.len();
        json!({
            "data": matches[offset.min(end)..end],
            "pagination": {
                "total": matches.len(),
                "hasNextPage": has_next,
                "nextCursor": has_next.then(|| end.to_string()),
            },
        })
    }

    /// `GET /api/wave-programs/<id>/repos`: Wave's fuzzy search over the
    /// catalogue, `REPO_PAGE` records per one-based page.
    fn repos(&self, url: &Url) -> Value {
        let query = Self::query(url);
        let page: usize = query.get("page").map_or(1, |page| page.parse().unwrap());
        let listed: Vec<&(String, String)> = self
            .world
            .catalogue
            .iter()
            .filter(|(name, _)| {
                query.get("search").is_none_or(|search| {
                    let name = name.to_ascii_lowercase();
                    tokens(search)
                        .iter()
                        .filter(|token| token.as_str() != "org")
                        .any(|token| name.contains(token))
                })
            })
            .collect();
        let start = (page - 1) * REPO_PAGE;
        let end = (start + REPO_PAGE).min(listed.len());
        let data: Vec<Value> = listed[start.min(end)..end]
            .iter()
            .map(|(name, id)| {
                json!({
                    "id": format!("record-{id}"),
                    "issueCount": self.world.issues_of(name).len(),
                    "repo": { "id": id, "gitHubRepoFullName": name },
                })
            })
            .collect();
        let unlisted = if query.contains_key("search") {
            0
        } else {
            self.world.catalogue_unlisted
        };
        json!({
            "data": data,
            "pagination": {
                "total": listed.len() as u64 + unlisted,
                "hasNextPage": end < listed.len(),
            },
        })
    }
}

impl HttpTransport for FakeWave {
    fn get(
        &self,
        _: &GetRequest,
        url: &Url,
        _: Duration,
    ) -> std::result::Result<HttpResponse, TransportError> {
        self.requests.lock().unwrap().push(url.clone());
        let path = url.path();
        let body = if path == "/api/wave-programs/stellar" {
            Some(json!({ "id": PROGRAM_ID, "slug": "stellar" }))
        } else if path == format!("/api/wave-programs/{PROGRAM_ID}/repos") {
            Some(self.repos(url))
        } else if path == "/api/issues" {
            Some(self.issues(url))
        } else if let Some(id) = path.strip_prefix("/api/issues/") {
            self.world
                .issues
                .iter()
                .find(|issue| issue["id"] == id)
                .cloned()
        } else {
            None
        };
        Ok(HttpResponse {
            status: if body.is_some() { 200 } else { 404 },
            headers: HeaderMap::new(),
            body: body.map_or_else(Vec::new, |body| serde_json::to_vec(&body).unwrap()),
        })
    }
}

fn source(transport: &FakeWave) -> Result<HttpWaveSource> {
    let gateway = Arc::new(Gateway::with_transport(
        200,
        HostPolicy {
            rate_per_second: 1000.0,
            burst: 1000,
            retry_base: Duration::ZERO,
            ..HostPolicy::default()
        },
        transport.clone(),
    )?);
    HttpWaveSource::with_base_url(gateway, "https://wave.example/")
}

fn config() -> EngineConfig {
    EngineConfig {
        max_requests: 50,
        ..EngineConfig::default()
    }
}

fn target_filter() -> Filter {
    Filter {
        repos: vec![TARGET.to_owned()],
        ..Filter::default()
    }
}

fn options(freshness: Freshness) -> ListingOptions {
    ListingOptions {
        freshness,
        ..ListingOptions::default()
    }
}

/// One `issues --repo org/hidden` run on `store` against `transport`.
fn list(store: &mut Store, transport: &FakeWave, freshness: Freshness) -> Result<Listing> {
    let source = source(transport)?;
    Engine::new(store, &source, config()).list("stellar", &target_filter(), options(freshness))
}

fn repo_of(row: &Value) -> &str {
    row["repo"]["gitHubRepoFullName"]
        .as_str()
        .unwrap_or_default()
}

fn numbers(listing: &Listing) -> Vec<u64> {
    let mut numbers: Vec<u64> = listing
        .data
        .iter()
        .map(|row| row["gitHubIssueNumber"].as_u64().unwrap())
        .collect();
    numbers.sort_unstable();
    numbers
}

/// Requests that asked Wave for a repository's issues by UUID.
fn repo_id_requests(transport: &FakeWave, id: &str) -> usize {
    transport
        .requests()
        .iter()
        .filter(|url| {
            url.path() == "/api/issues"
                && url
                    .query_pairs()
                    .any(|(key, value)| key == "repoId" && value == id)
        })
        .count()
}

fn requests_to(transport: &FakeWave, suffix: &str) -> usize {
    transport
        .requests()
        .iter()
        .filter(|url| url.path().ends_with(suffix))
        .count()
}

/// A program in which `org/alpha` and `org/beta` are listed by Wave's
/// repository search, while `org/hidden` holds issues #4 and #5 that only
/// the issue endpoints show. The catalogue is incomplete: Wave counts more
/// repositories than it lists.
fn hidden_world() -> World {
    let mut issues = vec![issue("org/alpha", "alpha-id", 1)];
    issues.push(issue(TARGET, TARGET_ID, 4));
    issues.push(issue(TARGET, TARGET_ID, 5));
    issues.push(issue("org/beta", "beta-id", 7));
    World {
        issues,
        catalogue: vec![
            ("org/alpha".into(), "alpha-id".into()),
            ("org/beta".into(), "beta-id".into()),
        ],
        catalogue_unlisted: 1,
        issue_search_blind: Vec::new(),
    }
}

fn assert_no_absence_claim(listing: &Listing) {
    assert!(
        listing
            .warnings
            .iter()
            .all(|warning| !warning.contains(ABSENT)),
        "{:?}",
        listing.warnings
    );
}

/// (a) The repository search misses, but an issue of the repository is
/// already cached: the listing succeeds with that repository's issues only.
#[test]
fn a_cached_issue_resolves_a_repository_the_search_misses() -> Result<()> {
    let transport = FakeWave::new(hidden_world());
    let mut store = Store::memory()?;
    store.upsert_issue(&issue(TARGET, TARGET_ID, 4), Utc::now())?;

    let listing = list(&mut store, &transport, Freshness::Default)?;

    assert_no_absence_claim(&listing);
    assert!(!listing.data.is_empty(), "{:?}", listing.warnings);
    assert!(
        listing.data.iter().all(|row| repo_of(row) == TARGET),
        "{:?}",
        listing.data
    );
    assert_eq!(numbers(&listing), [4, 5]);
    Ok(())
}

/// (b) The search misses and nothing is cached, but Wave's issue endpoint
/// shows the repository (its issue search by name, and the program's first
/// page, both hold its issues). The listing succeeds, and the UUID is
/// cached: an offline rerun makes no request, and an online rerun no longer
/// searches for the repository.
#[test]
fn an_issue_from_the_issue_endpoint_resolves_and_caches_the_repository() -> Result<()> {
    let transport = FakeWave::new(hidden_world());
    let mut store = Store::memory()?;

    let listing = list(&mut store, &transport, Freshness::Default)?;
    assert_no_absence_claim(&listing);
    assert_eq!(numbers(&listing), [4, 5], "{:?}", listing.warnings);
    assert!(listing.data.iter().all(|row| repo_of(row) == TARGET));

    let before = transport.count();
    let offline = list(&mut store, &transport, Freshness::Offline)?;
    assert_eq!(transport.count(), before, "offline runs make no request");
    assert_no_absence_claim(&offline);
    assert_eq!(numbers(&offline), [4, 5], "{:?}", offline.warnings);

    // Online again: the cached UUID answers, so no repository or issue
    // search repeats the resolution.
    let before = transport.requests().len();
    let again = list(&mut store, &transport, Freshness::Default)?;
    let later = &transport.requests()[before..];
    assert!(
        later.iter().all(|url| !url.path().ends_with("/repos")
            && !url.query_pairs().any(|(key, _)| key == "search")),
        "{later:?}"
    );
    assert_eq!(numbers(&again), [4, 5], "{:?}", again.warnings);
    Ok(())
}

/// (c) Wave's fuzzy repository and issue searches return a similarly named
/// but different repository, `other/hidden-tools`: it is never taken for
/// `org/hidden`. `org/hidden`'s own issues are only on the program's second
/// issue page.
#[test]
fn a_similarly_named_repository_is_never_taken_for_the_one_asked_for() -> Result<()> {
    let mut issues = fillers("org/alpha", "alpha-id", 60);
    issues.extend([
        issue("other/hidden-tools", "tools-id", 8),
        issue("org/hidden-tools", "org-tools-id", 9),
    ]);
    issues.extend(fillers("org/beta", "beta-id", 60));
    issues.extend([issue(TARGET, TARGET_ID, 4), issue(TARGET, TARGET_ID, 5)]);
    let world = World {
        issues,
        catalogue: vec![
            ("org/alpha".into(), "alpha-id".into()),
            ("org/beta".into(), "beta-id".into()),
            ("other/hidden-tools".into(), "tools-id".into()),
            ("org/hidden-tools".into(), "org-tools-id".into()),
        ],
        catalogue_unlisted: 3,
        issue_search_blind: vec![TARGET.into()],
    };
    let transport = FakeWave::new(world);
    let mut store = Store::memory()?;

    let result = list(&mut store, &transport, Freshness::Default);

    assert_eq!(repo_id_requests(&transport, "tools-id"), 0);
    assert_eq!(repo_id_requests(&transport, "org-tools-id"), 0);
    let listing = result?;
    assert_no_absence_claim(&listing);
    assert!(
        listing.data.iter().all(|row| repo_of(row) == TARGET),
        "{:?}",
        listing.data
    );
    // An offline rerun never serves a near match either.
    let offline = list(&mut store, &transport, Freshness::Offline)?;
    assert!(
        offline.data.iter().all(|row| repo_of(row) == TARGET),
        "{:?}",
        offline.data
    );
    Ok(())
}

/// (d) A complete, small catalogue (every page read, as many repositories
/// as Wave counts) lacks the repository, and no issue shows it: a definite
/// refusal once `dwave repos` has cached that catalogue.
#[test]
fn a_complete_catalogue_without_the_repository_is_a_definite_refusal() -> Result<()> {
    let world = World {
        issues: vec![
            issue("org/alpha", "alpha-id", 1),
            issue("other/hidden-tools", "tools-id", 8),
            issue("org/beta", "beta-id", 7),
        ],
        // Three repositories over two pages of the fake's listing.
        catalogue: vec![
            ("org/alpha".into(), "alpha-id".into()),
            ("org/beta".into(), "beta-id".into()),
            ("other/hidden-tools".into(), "tools-id".into()),
        ],
        catalogue_unlisted: 0,
        issue_search_blind: Vec::new(),
    };
    let transport = FakeWave::new(world);
    let mut store = Store::memory()?;

    // `dwave repos` caches the whole catalogue; only that complete,
    // unfiltered catalogue proves absence (a fuzzy search never does).
    {
        let source = source(&transport)?;
        Engine::new(&mut store, &source, config()).ranked_repos(
            "stellar",
            &RepoOptions {
                freshness: Freshness::Default,
                limit: 100,
                ..RepoOptions::default()
            },
        )?;
    }
    let error = list(&mut store, &transport, Freshness::Default)
        .expect_err("a complete catalogue lacks the repository");
    assert!(error.to_string().contains(ABSENT), "{error:#}");
    assert_eq!(repo_id_requests(&transport, "tools-id"), 0);
    Ok(())
}

/// (e) Nothing resolves the repository and the catalogue is incomplete
/// (Wave counts more repositories than it lists): never a definite
/// refusal, but a warning or an error that says it is unresolved.
#[test]
fn an_incomplete_catalogue_never_proves_a_repository_absent() -> Result<()> {
    let world = World {
        issues: fillers("org/alpha", "alpha-id", 150),
        catalogue: vec![
            ("org/alpha".into(), "alpha-id".into()),
            ("other/hidden-tools".into(), "tools-id".into()),
        ],
        catalogue_unlisted: 40,
        issue_search_blind: Vec::new(),
    };
    let transport = FakeWave::new(world);
    let mut store = Store::memory()?;

    match list(&mut store, &transport, Freshness::Default) {
        Ok(listing) => {
            assert_no_absence_claim(&listing);
            assert!(listing.data.is_empty(), "{:?}", listing.data);
            assert!(
                !listing.warnings.is_empty(),
                "an unresolved repository is not silent"
            );
        }
        Err(error) => assert!(!format!("{error:#}").contains(ABSENT), "{error:#}"),
    }
    assert_eq!(repo_id_requests(&transport, "tools-id"), 0);
    Ok(())
}

/// (f) Offline with nothing cached: no request, and no claim that the
/// repository is absent.
#[test]
fn offline_without_a_cache_makes_no_request_and_claims_nothing() -> Result<()> {
    let transport = FakeWave::new(hidden_world());
    let mut store = Store::memory()?;

    match list(&mut store, &transport, Freshness::Offline) {
        Ok(listing) => {
            assert_no_absence_claim(&listing);
            assert!(listing.data.is_empty());
        }
        Err(error) => assert!(!format!("{error:#}").contains(ABSENT), "{error:#}"),
    }
    assert_eq!(transport.count(), 0, "{:?}", transport.requests());
    assert_eq!(requests_to(&transport, "/repos"), 0);
    Ok(())
}

/// A program in which `org/hidden` has no Wave issue at all: nothing but a
/// cached UUID can resolve it, and its scope is legitimately empty.
fn issueless_world() -> World {
    let mut world = hidden_world();
    world
        .issues
        .retain(|issue| issue["repo"]["id"] != TARGET_ID);
    world
}

/// The `--state open --unassigned --no-pr` scope of `org/hidden`.
fn unassigned_target() -> Filter {
    Filter {
        assigned: Some(false),
        has_pr: Some(false),
        ..target_filter()
    }
}

/// A file-backed cache in the test target directory, so a test can age
/// rows with SQL.
fn file_store(name: &str) -> Result<(Store, std::path::PathBuf)> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!(
            "repo_resolution-{name}-{}-{unique}",
            std::process::id()
        ))
        .join("cache.db");
    Ok((Store::open(&path)?, path))
}

/// (g) A cached UUID that was last confirmed long ago selects an empty
/// scope, and nothing Wave serves can confirm it. The first run rechecks it
/// and reports the empty result as partial; a run within `listing_ttl`
/// neither repeats the recheck nor reports partial, so the cached empty
/// listing is served without a request and discovery is not deferred.
#[test]
fn an_unconfirmed_uuid_is_rechecked_at_most_once_per_listing_ttl() -> Result<()> {
    let transport = FakeWave::new(issueless_world());
    let (mut store, path) = file_store("recheck-once")?;
    let two_days_ago = (Utc::now() - chrono::TimeDelta::days(2)).timestamp_millis();
    rusqlite::Connection::open(&path)?.execute(
        "INSERT INTO repos VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![PROGRAM_ID, TARGET, TARGET_ID, two_days_ago],
    )?;
    let discover = ListingOptions {
        new_since_last: true,
        ..options(Freshness::Default)
    };
    let run = |store: &mut Store| -> Result<Listing> {
        let source = source(&transport)?;
        Engine::new(store, &source, config()).list("stellar", &unassigned_target(), discover)
    };

    let first = run(&mut store)?;
    assert!(first.data.is_empty());
    assert!(first.partial && !first.total_exact, "{:?}", first.warnings);
    assert!(
        first.warnings.iter().any(|warning| warning.starts_with(
            "the listing under repository org/hidden's cached Wave UUID held none of its issues, and the UUID could not be rechecked"
        ) && warning.contains("`dwave issue show org/hidden#N`")
            && !warning.contains("--fresh")),
        "{:?}",
        first.warnings
    );
    assert!(requests_to(&transport, "/repos") > 0);

    let before = transport.count();
    let second = run(&mut store)?;
    assert_eq!(
        transport.count(),
        before,
        "{:?}",
        &transport.requests()[before..]
    );
    assert!(second.data.is_empty());
    assert!(
        !second.partial && second.total_exact,
        "{:?}",
        second.warnings
    );
    assert!(
        second
            .warnings
            .iter()
            .all(|warning| !warning.contains("deferred")),
        "{:?}",
        second.warnings
    );
    assert!(
        second.warnings.iter().any(|warning| warning
            .contains("a recheck within listing_ttl could not confirm the UUID")
            && warning.contains("`dwave issue show org/hidden#N`")),
        "{:?}",
        second.warnings
    );
    Ok(())
}

/// (h) `--explain` of a scope whose repository can be neither resolved nor
/// proven absent: the run would list nothing, so explain neither probes nor
/// reports the program-wide sync's size, and it carries the run's warning.
#[test]
fn explain_of_an_unresolved_repository_probes_nothing() -> Result<()> {
    let transport = FakeWave::new(issueless_world());
    let mut store = Store::memory()?;
    let source = source(&transport)?;
    let whole_set = ListingOptions {
        all: true,
        ..options(Freshness::Default)
    };
    let (plan, warnings) = Engine::new(&mut store, &source, config()).explain_measured(
        "stellar",
        &unassigned_target(),
        whole_set,
    )?;
    let probes = transport
        .requests()
        .iter()
        .filter(|url| {
            url.path() == "/api/issues"
                && url
                    .query_pairs()
                    .any(|(key, value)| key == "limit" && value == "1")
        })
        .count();
    assert_eq!(probes, 0, "{:?}", transport.requests());
    assert!(plan.measured.is_some_and(|spent| !spent.probe));
    assert_eq!(plan.estimated_issues, None);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.starts_with("could not resolve repository org/hidden")),
        "{warnings:?}"
    );

    // The run says the same and lists nothing.
    let listing = Engine::new(&mut store, &source, config()).list(
        "stellar",
        &unassigned_target(),
        whole_set,
    )?;
    assert!(listing.data.is_empty() && listing.partial);
    assert!(listing
        .warnings
        .iter()
        .any(|warning| warning.starts_with("could not resolve repository org/hidden")));
    Ok(())
}

const SMALL: &str = "org/small";
const SMALL_ID: &str = "small-id";

/// A program far larger than a tight budget, with one small repository that
/// Wave's repository search finds.
fn large_world() -> World {
    let mut issues = fillers("org/large", "large-id", 7_500);
    issues.push(issue(SMALL, SMALL_ID, 1));
    World {
        issues,
        catalogue: vec![(SMALL.into(), SMALL_ID.into())],
        ..World::default()
    }
}

fn list_small(
    store: &mut Store,
    transport: &FakeWave,
    max_requests: u64,
    freshness: Freshness,
) -> Result<Listing> {
    let source = source(transport)?;
    let config = EngineConfig {
        max_requests,
        ..EngineConfig::default()
    };
    let filter = Filter {
        repos: vec![SMALL.to_owned()],
        assigned: Some(false),
        ..Filter::default()
    };
    let options = ListingOptions {
        all: true,
        ..options(freshness)
    };
    Engine::new(store, &source, config).list("stellar", &filter, options)
}

/// The program's page count is not what the named repository costs, and
/// `--repo` was already given.
fn assert_repository_scoped(error: &str) {
    assert!(error.contains(SMALL), "{error}");
    assert!(!error.contains("page requests"), "{error}");
    assert!(!error.contains("narrow with --repo"), "{error}");
}

#[test]
fn a_budget_too_small_for_the_repo_lookup_is_not_a_program_wide_estimate() -> Result<()> {
    let mut store = Store::memory()?;
    let transport = FakeWave::new(large_world());

    let error = list_small(&mut store, &transport, 3, Freshness::Default)
        .unwrap_err()
        .to_string();
    assert_repository_scoped(&error);
    assert!(error.contains("before looking up repository"), "{error}");
    assert!(error.contains("rerun the same command"), "{error}");
    assert!(error.contains("--max-requests 20"), "{error}");
    assert!(transport.count() <= 3, "the cap holds");

    // What the first run cached leaves the same cap enough for the lookup,
    // the probe and the repository's one page.
    let before = transport.count();
    let listing = list_small(&mut store, &transport, 3, Freshness::Default)?;
    assert_eq!(numbers(&listing), [1]);
    assert!(!listing.partial, "{:?}", listing.warnings);
    assert_eq!(transport.count() - before, 3);
    assert_eq!(repo_id_requests(&transport, SMALL_ID), 2);
    Ok(())
}

#[test]
fn a_rerun_is_suggested_only_when_the_same_cap_can_get_further() -> Result<()> {
    // Two requests never cover the lookup, the probe and a page; a --fresh
    // run spends the program request again.
    for (max_requests, freshness) in [(2, Freshness::Default), (3, Freshness::Fresh)] {
        let mut store = Store::memory()?;
        let transport = FakeWave::new(large_world());
        let error = list_small(&mut store, &transport, max_requests, freshness)
            .unwrap_err()
            .to_string();
        assert_repository_scoped(&error);
        assert!(!error.contains("same command"), "{error}");
        assert!(error.contains("rerun with --max-requests 20"), "{error}");
    }

    // The search spent the budget on similar names; a rerun would repeat it.
    let mut world = large_world();
    world.catalogue = (0..6)
        .map(|n| (format!("org/small-{n}"), format!("similar-{n}")))
        .collect();
    let mut store = Store::memory()?;
    let transport = FakeWave::new(world);
    let error = list_small(&mut store, &transport, 4, Freshness::Default)
        .unwrap_err()
        .to_string();
    assert_repository_scoped(&error);
    assert!(error.contains("before finding repository"), "{error}");
    assert!(!error.contains("same command"), "{error}");
    assert!(error.contains("rerun with --max-requests 20"), "{error}");
    Ok(())
}

#[test]
fn a_resolved_repository_over_budget_reports_its_own_size() -> Result<()> {
    let mut world = large_world();
    world.issues.extend(fillers(SMALL, SMALL_ID, 1_000));
    let mut store = Store::memory()?;
    let transport = FakeWave::new(world);
    let error = list_small(&mut store, &transport, 5, Freshness::Default)
        .unwrap_err()
        .to_string();
    assert!(error.contains("about 11 page requests"), "{error}");
    assert!(!error.contains("narrow with --repo"), "{error}");
    Ok(())
}
