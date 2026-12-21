//! A first full sync larger than the default request budget, end to end
//! through `HttpWaveSource` and the `Gateway` with a fake transport.

use anyhow::Result;
use reqwest::header::HeaderMap;
use reqwest::Url;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wave_core::engine::{Engine, EngineConfig, ListingOptions, AUTO_MAX_REQUESTS};
use wave_core::gateway::{Gateway, GetRequest, HostPolicy, HttpResponse, HttpTransport};
use wave_core::repos::available_filter;
use wave_core::source::HttpWaveSource;
use wave_core::store::Store;

const PROGRAM_ID: &str = "program-id";

/// Answers a program record and a scope of `pages` full issue pages.
#[derive(Clone)]
struct FakeWave {
    pages: u64,
    requests: Arc<Mutex<u64>>,
    /// Answer this page (by cursor) with HTTP 400, interrupting the sync.
    fail_at: Arc<Mutex<Option<u64>>>,
    /// End the listing after this many pages while still counting `pages`.
    served: Arc<Mutex<Option<u64>>>,
    /// The first this many rows of the first page belong to another
    /// program; Wave's count includes them once.
    foreign: Arc<Mutex<u64>>,
    /// The first row of every page is one and the same row of another
    /// program.
    repeat_foreign: Arc<Mutex<bool>>,
}

impl FakeWave {
    fn new(pages: u64) -> Self {
        Self {
            pages,
            requests: Arc::default(),
            fail_at: Arc::default(),
            served: Arc::default(),
            foreign: Arc::default(),
            repeat_foreign: Arc::default(),
        }
    }

    fn repeat_foreign(&self, on: bool) {
        *self.repeat_foreign.lock().unwrap() = on;
    }

    fn foreign(&self, rows: u64) {
        *self.foreign.lock().unwrap() = rows;
    }

    fn serve(&self, pages: Option<u64>) {
        *self.served.lock().unwrap() = pages;
    }

    fn fail_at(&self, page: Option<u64>) {
        *self.fail_at.lock().unwrap() = page;
    }

    fn requests(&self) -> u64 {
        *self.requests.lock().unwrap()
    }

    fn page(&self, url: &Url) -> Value {
        let query = |key: &str| {
            url.query_pairs()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.into_owned())
        };
        let limit: u64 = query("limit").unwrap().parse().unwrap();
        let page: u64 = query("cursor").map_or(0, |cursor| cursor.parse().unwrap());
        let foreign = *self.foreign.lock().unwrap();
        let repeat_foreign = *self.repeat_foreign.lock().unwrap();
        let data: Vec<Value> = (0..limit)
            .map(|row| {
                let number = page * 100 + row + 1;
                if repeat_foreign && row == 0 {
                    return json!({
                        "id": "foreign-issue",
                        "waveProgramId": "other-program",
                        "title": "Another program's issue",
                        "state": "open",
                        "gitHubIssueNumber": 1,
                        "repo": { "gitHubRepoFullName": "other/repo" },
                        "updatedAt": "2026-12-01T00:00:00Z",
                    });
                }
                json!({
                    "id": format!("issue-{number}"),
                    "waveProgramId": if number <= foreign { "other-program" } else { PROGRAM_ID },
                    "title": format!("Issue {number}"),
                    "state": "open",
                    "points": 100,
                    "assignedApplicant": null,
                    "prLink": null,
                    "gitHubIssueNumber": number,
                    "repo": { "gitHubRepoFullName": "owner/repo" },
                    "updatedAt": "2026-12-01T00:00:00Z",
                })
            })
            .collect();
        let next = page + 1;
        let served = self.served.lock().unwrap().unwrap_or(self.pages);
        let has_next = limit == 1 || next < served;
        json!({
            "data": data,
            "pagination": {
                "total": self.pages * 100,
                "hasNextPage": has_next,
                "nextCursor": has_next.then(|| next.to_string()),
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
    ) -> std::result::Result<HttpResponse, wave_core::gateway::TransportError> {
        *self.requests.lock().unwrap() += 1;
        let body = if url.path().ends_with("/wave-programs/stellar") {
            json!({ "id": PROGRAM_ID })
        } else {
            assert!(url.path().ends_with("/issues"), "unexpected {url}");
            let cursor = url
                .query_pairs()
                .find(|(name, _)| name == "cursor")
                .map(|(_, value)| value.parse::<u64>().unwrap());
            if cursor.is_some() && cursor == *self.fail_at.lock().unwrap() {
                return Ok(HttpResponse {
                    status: 400,
                    headers: HeaderMap::new(),
                    body: Vec::new(),
                });
            }
            self.page(url)
        };
        Ok(HttpResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: serde_json::to_vec(&body).unwrap(),
        })
    }
}

fn gateway(transport: &FakeWave, cap: u32) -> Arc<Gateway> {
    Arc::new(
        Gateway::with_transport(
            cap,
            HostPolicy {
                rate_per_second: 1000.0,
                burst: 1000,
                retry_base: Duration::ZERO,
                ..HostPolicy::default()
            },
            transport.clone(),
        )
        .unwrap(),
    )
}

fn sync_options() -> ListingOptions {
    ListingOptions {
        sync: true,
        limit: 1,
        ..ListingOptions::default()
    }
}

/// The CLI's engine config: the default budget of 50, raised by itself up
/// to `ceiling` unless `--max-requests` was given.
fn config(ceiling: Option<u64>) -> EngineConfig {
    EngineConfig {
        max_requests: 50,
        auto_max_requests: ceiling,
        ..EngineConfig::default()
    }
}

#[test]
fn a_first_full_sync_over_the_default_budget_raises_it_and_completes() -> Result<()> {
    let transport = FakeWave::new(120);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway), "https://wave.example/")?;
    let mut store = Store::memory()?;
    let listing = Engine::new(&mut store, &source, config(Some(AUTO_MAX_REQUESTS))).list(
        "stellar",
        &available_filter(),
        sync_options(),
    )?;

    assert!(!listing.partial, "{:?}", listing.warnings);
    assert_eq!(listing.total, 12_000);
    // The program record, the size probe, and every page.
    assert_eq!(transport.requests(), 122);
    // 2 spent + 120 pages + 5% spare, rounded up to a multiple of ten.
    assert_eq!(listing.plan.max_requests, 130);
    assert_eq!(gateway.remaining(), 8);
    assert_eq!(
        listing.warnings,
        ["this scope's full sync needs about 120 page requests, more than the 48 left in the request budget of 50; raised it to 130 for this run (pass --max-requests to cap it)"]
    );

    Ok(())
}

#[test]
fn an_explicit_max_requests_stays_a_strict_cap() -> Result<()> {
    let transport = FakeWave::new(120);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway), "https://wave.example/")?;
    let mut store = Store::memory()?;
    let error = Engine::new(&mut store, &source, config(None))
        .list("stellar", &available_filter(), sync_options())
        .unwrap_err();
    assert!(
        error.to_string().starts_with(
            "scope needs about 120 page requests after the probe, with 48 remaining; rerun once with --max-requests 130"
        ),
        "{error}"
    );
    assert_eq!(transport.requests(), 2);
    assert_eq!(gateway.remaining(), 48);
    Ok(())
}

#[test]
fn a_scope_beyond_the_ceiling_still_asks_for_max_requests() -> Result<()> {
    let transport = FakeWave::new(120);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway), "https://wave.example/")?;
    let mut store = Store::memory()?;
    let error = Engine::new(&mut store, &source, config(Some(100)))
        .list("stellar", &available_filter(), sync_options())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rerun once with --max-requests 130"),
        "{error}"
    );
    assert_eq!(transport.requests(), 2);
    Ok(())
}

#[test]
fn explain_says_the_run_raises_its_own_budget() -> Result<()> {
    let transport = FakeWave::new(120);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway), "https://wave.example/")?;
    let mut store = Store::memory()?;
    let (plan, _) = Engine::new(&mut store, &source, config(Some(AUTO_MAX_REQUESTS)))
        .explain_measured("stellar", &available_filter(), sync_options())?;
    assert_eq!(plan.estimated_requests, Some(120));
    assert_eq!(plan.suggested_max_requests, None);
    assert_eq!(plan.auto_max_requests, Some(130));

    // With an explicit cap the plan suggests a value instead.
    let (plan, _) = Engine::new(&mut store, &source, config(None)).explain_measured(
        "stellar",
        &available_filter(),
        sync_options(),
    )?;
    assert_eq!(plan.auto_max_requests, None);
    assert_eq!(plan.suggested_max_requests, Some(130));
    Ok(())
}

#[test]
fn a_resumed_full_sync_raises_the_budget_too() -> Result<()> {
    let transport = FakeWave::new(120);
    let mut store = Store::memory()?;
    // The first run raises its budget and stops at page 30.
    transport.fail_at(Some(30));
    let gateway_one = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway_one), "https://wave.example/")?;
    assert!(
        Engine::new(&mut store, &source, config(Some(AUTO_MAX_REQUESTS)))
            .list("stellar", &available_filter(), sync_options())
            .is_err()
    );
    transport.fail_at(None);
    let before = transport.requests();

    // A later run, at the default budget again, resumes the rest.
    let gateway_two = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway_two), "https://wave.example/")?;
    let listing = Engine::new(&mut store, &source, config(Some(AUTO_MAX_REQUESTS))).list(
        "stellar",
        &available_filter(),
        sync_options(),
    )?;
    assert!(!listing.partial, "{:?}", listing.warnings);
    assert_eq!(listing.total, 12_000);
    // Pages 30 to 119, and no probe.
    assert_eq!(transport.requests() - before, 90);
    assert_eq!(
        listing.warnings,
        ["the rest of this scope's full sync needs about 90 page requests, more than the 50 left in the request budget of 50; raised it to 100 for this run (pass --max-requests to cap it)"]
    );
    Ok(())
}

#[test]
fn the_ceiling_bounds_the_shared_gateway_across_engines() -> Result<()> {
    let transport = FakeWave::new(120);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(Arc::clone(&gateway), "https://wave.example/")?;
    let ceiling = Some(200);
    // The first engine raises the shared cap to 130.
    let mut store = Store::memory()?;
    Engine::new(&mut store, &source, config(ceiling)).list(
        "stellar",
        &available_filter(),
        sync_options(),
    )?;
    // A second engine on the same gateway would need it past 200.
    let mut other = Store::memory()?;
    let error = Engine::new(&mut other, &source, config(ceiling))
        .list("stellar", &available_filter(), sync_options())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("scope needs about 120 page requests"),
        "{error}"
    );
    assert_eq!(gateway.remaining(), 6);
    assert_eq!(transport.requests(), 124);
    Ok(())
}

#[test]
fn a_full_sync_short_of_waves_count_is_never_published_as_complete() -> Result<()> {
    let transport = FakeWave::new(3);
    let mut store = Store::memory()?;
    let full = ListingOptions {
        full: true,
        ..sync_options()
    };
    let list = |store: &mut Store, options| {
        let gateway = gateway(&transport, 50);
        let source = HttpWaveSource::with_base_url(gateway, "https://wave.example/")?;
        Engine::new(store, &source, config(Some(AUTO_MAX_REQUESTS))).list(
            "stellar",
            &available_filter(),
            options,
        )
    };
    let complete = list(&mut store, sync_options())?;
    assert!(!complete.partial && complete.total_exact);
    assert_eq!(complete.total, 300);

    // Wave counts 300 issues but its pages end after 200.
    transport.serve(Some(2));
    let short = list(&mut store, full)?;
    assert!(short.partial && !short.total_exact, "{:?}", short.warnings);
    assert_eq!(short.total, 200);
    assert!(
        short.warnings.iter().any(|warning| warning
            .starts_with("Wave counts 300 issues in this scope but its last full sync listed 200")),
        "{:?}",
        short.warnings
    );
    // The issues the short sync missed are not marked as gone.
    assert_eq!(store.stats()?.stale_memberships, 0);

    // A full sync that reads Wave's count again is complete.
    transport.serve(None);
    let again = list(&mut store, full)?;
    assert!(!again.partial && again.total_exact, "{:?}", again.warnings);
    assert_eq!(again.total, 300);
    Ok(())
}

#[test]
fn a_count_wave_never_meets_is_accepted_after_two_equal_shortfalls() -> Result<()> {
    let transport = FakeWave::new(3);
    let mut store = Store::memory()?;
    let full = ListingOptions {
        full: true,
        ..sync_options()
    };
    let list = |store: &mut Store, options| {
        let gateway = gateway(&transport, 50);
        let source = HttpWaveSource::with_base_url(gateway, "https://wave.example/")?;
        Engine::new(store, &source, config(Some(AUTO_MAX_REQUESTS))).list(
            "stellar",
            &available_filter(),
            options,
        )
    };
    // Wave counts 300 issues but its pages always end after 200.
    transport.serve(Some(2));
    let first = list(&mut store, sync_options())?;
    assert!(first.partial && !first.total_exact, "{:?}", first.warnings);
    assert!(
        first.warnings.iter().any(|warning| warning.contains(
            "a full sync after listing_ttl retries it when the request budget allows, or rerun with --full"
        )),
        "{:?}",
        first.warnings
    );

    // The same shortfall again: the listing is all Wave serves.
    let second = list(&mut store, full)?;
    assert!(
        !second.partial && second.total_exact,
        "{:?}",
        second.warnings
    );
    assert_eq!(second.total, 200);
    assert!(
        second.warnings.iter().any(|warning| warning.starts_with(
            "Wave counts 300 issues in this scope but its last two full syncs both listed only 200"
        )),
        "{:?}",
        second.warnings
    );
    let discovery = list(
        &mut store,
        ListingOptions {
            new_since_last: true,
            ..sync_options()
        },
    )?;
    assert!(
        discovery
            .warnings
            .iter()
            .all(|warning| !warning.contains("deferred")),
        "{:?}",
        discovery.warnings
    );

    // A different shortfall is short again.
    transport.serve(Some(1));
    let third = list(&mut store, full)?;
    assert!(third.partial && !third.total_exact, "{:?}", third.warnings);

    // And a complete full sync clears it all.
    transport.serve(None);
    let complete = list(&mut store, full)?;
    assert!(
        !complete.partial && complete.total_exact,
        "{:?}",
        complete.warnings
    );
    assert!(complete.warnings.is_empty(), "{:?}", complete.warnings);
    Ok(())
}

#[test]
fn rows_of_other_programs_count_toward_waves_total() -> Result<()> {
    let transport = FakeWave::new(3);
    transport.foreign(5);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(gateway, "https://wave.example/")?;
    let mut store = Store::memory()?;
    let listing = Engine::new(&mut store, &source, config(Some(AUTO_MAX_REQUESTS))).list(
        "stellar",
        &available_filter(),
        sync_options(),
    )?;
    assert!(
        !listing.partial && listing.total_exact,
        "{:?}",
        listing.warnings
    );
    assert_eq!(listing.total, 295);
    Ok(())
}

#[test]
fn a_row_of_another_program_served_twice_counts_once() -> Result<()> {
    // Every page serves the same row of another program, which Wave counts
    // once: the sync is short of Wave's count by the rows it never served.
    let transport = FakeWave::new(3);
    transport.repeat_foreign(true);
    let gateway = gateway(&transport, 50);
    let source = HttpWaveSource::with_base_url(gateway, "https://wave.example/")?;
    let mut store = Store::memory()?;
    let listing = Engine::new(&mut store, &source, config(Some(AUTO_MAX_REQUESTS))).list(
        "stellar",
        &available_filter(),
        sync_options(),
    )?;
    // 3 pages of 99 own rows plus 1 repeated foreign row: 298 distinct.
    assert!(
        listing.partial && !listing.total_exact,
        "{:?}",
        listing.warnings
    );
    assert!(
        listing.warnings.iter().any(|warning| warning
            .starts_with("Wave counts 300 issues in this scope but its last full sync listed 298")),
        "{:?}",
        listing.warnings
    );
    Ok(())
}
