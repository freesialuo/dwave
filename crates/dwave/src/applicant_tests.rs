use super::{tests::FakeGitHub, *};
use wave_core::{
    applications::summarize,
    github::{cache_status, GhIssueStatus},
};

fn app<'a>(config: &'a Config, token: Option<&str>, transport: FakeGitHub) -> App<'a> {
    let mut app = App::new(
        config,
        Store::memory().unwrap(),
        Some(1),
        Freshness::Default,
        Utc::now(),
    )
    .unwrap();
    app.github_token = Some(token.map(str::to_owned));
    app.gateway = Arc::new(Gateway::with_transport(1, HostPolicy::default(), transport).unwrap());
    app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
    app
}

fn rows(count: usize) -> Vec<Value> {
    (1..=count)
        .map(|number| {
            json!({
                "id": format!("issue-{number}"), "gitHubIssueNumber": number,
                "repo": {"gitHubRepoFullName": "o/r"}, "pendingApplicationsCount": 0,
            })
        })
        .collect()
}

fn seed(app: &App, number: usize, state: &str, applicants: &[&str]) {
    let mut status = GhIssueStatus::new("o/r", state, [], []);
    let found = applicants
        .iter()
        .map(|login| (Some(app.now), login.to_string()));
    status.applications = Some(Box::new(summarize(found, false)));
    cache_status(&app.store, "o/r", number as u64, Some(&status), app.now).unwrap();
}

#[test]
fn exhausted_graphql_budget_keeps_later_cached_matches_and_defers_only_unknowns() {
    let config = Config::default();
    let mut repo = json!({});
    for number in 1..=BATCH_SIZE {
        repo[format!("i{number}")] = json!({
            "state": "OPEN", "assignees": {"nodes": []},
            "closedByPullRequestsReferences": {"nodes": []},
            "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []},
            "comments": {"pageInfo": {"hasPreviousPage": false}, "nodes": []},
        });
    }
    let fake = FakeGitHub::new(vec![], vec![json!({"data": {"r0": repo}})]);
    let app = app(&config, Some("fixture-token"), fake);
    seed(&app, BATCH_SIZE + 2, "open", &[]);
    seed(&app, BATCH_SIZE + 3, "open", &["alice"]);
    let mut warnings = Vec::new();
    let (kept, check, waiting) = app
        .github_check(
            rows(BATCH_SIZE + 3),
            CheckScope::New,
            None,
            Some(ApplicantFilter {
                max: 0,
                available: false,
            }),
            &mut warnings,
        )
        .unwrap();
    assert_eq!(app.gateway.metrics().requests, 1);
    assert_eq!(kept.len(), BATCH_SIZE + 1);
    assert_eq!(kept.last().unwrap()["gitHubIssueNumber"], BATCH_SIZE + 2);
    assert_eq!(waiting, [format!("issue-{}", BATCH_SIZE + 1)]);
    assert_eq!(
        (check.unverified, check.removed, check.unchecked),
        (1, 1, 0)
    );
    let counts = check.applicants.unwrap();
    assert_eq!((counts.unknown, counts.over_limit), (1, 1));
    assert!(warnings.iter().any(|s| s.contains("--max-requests")));
}

#[test]
fn rest_budget_spent_before_the_timeline_cannot_certify_zero_applicants() {
    let config = Config::default();
    let fake = FakeGitHub::new(
        vec![(
            "https://api.github.com/repos/o/r/issues/1",
            json!({"state": "open", "assignees": []}),
        )],
        vec![],
    );
    let app = app(&config, None, fake);
    let mut warnings = Vec::new();
    let (kept, check, waiting) = app
        .github_check(
            rows(1),
            CheckScope::New,
            None,
            Some(ApplicantFilter {
                max: 0,
                available: true,
            }),
            &mut warnings,
        )
        .unwrap();
    assert_eq!(app.gateway.metrics().requests, 1);
    assert!(kept.is_empty());
    assert_eq!(waiting, ["issue-1"]);
    assert_eq!(check.applicants.unwrap().unknown, 1);
    assert!(warnings.iter().any(|s| s.contains("--max-requests")));
}

#[test]
fn offline_lookahead_counts_only_matches_and_stops_before_the_next_gap() {
    let config = Config::default();
    for available in [false, true] {
        let mut app = app(
            &config,
            Some("fixture-token"),
            FakeGitHub::new(vec![], vec![]),
        );
        app.freshness = Freshness::Offline;
        seed(&app, 1, "open", &["alice"]);
        seed(&app, 2, "open", &[]);
        seed(&app, 4, "open", &[]);
        let mut warnings = Vec::new();
        let (kept, check, waiting) = app
            .github_check(
                rows(5),
                CheckScope::Matching,
                Some(2),
                Some(ApplicantFilter { max: 0, available }),
                &mut warnings,
            )
            .unwrap();
        assert_eq!(app.gateway.metrics().requests, 0);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["gitHubIssueNumber"], 2);
        assert_eq!(kept[1]["gitHubIssueNumber"], 4);
        assert_eq!(waiting, ["issue-3"]);
        assert_eq!((check.unverified, check.unchecked), (1, 1));
        assert_eq!(check.applicants.unwrap().unknown, 1);
    }
}

#[test]
fn an_applicant_only_page_does_not_require_availability_or_fetch_beyond_lookahead() {
    let config = Config::default();
    for token in [Some("fixture-token"), None] {
        let app = app(&config, token, FakeGitHub::new(vec![], vec![]));
        seed(&app, 1, "closed", &["alice"]);
        seed(&app, 2, "open", &[]);
        let mut warnings = Vec::new();
        let (kept, check, waiting) = app
            .github_check(
                rows(3),
                CheckScope::Matching,
                Some(2),
                Some(ApplicantFilter {
                    max: 1,
                    available: false,
                }),
                &mut warnings,
            )
            .unwrap();
        assert_eq!(app.gateway.metrics().requests, 0);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["github"]["applications"]["count"], 1);
        assert_eq!((check.unverified, check.unchecked), (0, 1));
        assert!(waiting.is_empty() && warnings.is_empty(), "{warnings:?}");
    }
}
