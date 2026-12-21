use super::{
    tests::{wave_issue, wave_page, FakeGitHub, WAVE_ISSUES, WAVE_PROGRAM},
    *,
};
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

fn wave_query(app: &mut App, selector: &str, extra: &[&str]) -> Result<Report> {
    let cli = Cli::try_parse_from(
        ["dwave", "issues", "--github", "--applicants-wave", selector]
            .into_iter()
            .chain(extra.iter().copied()),
    )?;
    app.run(&cli.command, "stellar")
}

fn open_node(comments: Value) -> Value {
    json!({
        "state":"OPEN", "assignees":{"nodes":[]}, "closedByPullRequestsReferences":{"nodes":[]},
        "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[]},
        "comments":{"pageInfo":{"hasPreviousPage":false},"nodes":comments}
    })
}

#[test]
fn carryover_issues_share_one_read_but_not_discovery_queues() -> Result<()> {
    let config = Config::default();
    let schedule = wave_page(vec![
        json!({"id":"w1","waveNumber":1, "startDate":"2020-01-01T00:00:00Z", "endDate":"2021-01-01T00:00:00Z"}),
        json!({"id":"w2","waveNumber":2, "startDate":"2021-01-01T00:00:00Z", "endDate":"2100-01-01T00:00:00Z"}),
    ]);
    let mut carry = wave_issue(1);
    carry["id"] = json!("b3fc2d82-1fdf-4da3-8be6-bac0982cf43d");
    let comment = json!({"createdAt":"2020-01-01T00:00:00Z", "body":"has applied to work on this issue",
        "author":{"__typename":"User", "login":"alice"}});
    let fake = FakeGitHub::new(
        vec![
            (WAVE_PROGRAM, json!({"id":"program-id", "slug":"stellar"})),
            (
                "https://wave-api.drips.network/api/wave-programs/program-id/waves",
                schedule,
            ),
            (WAVE_ISSUES, wave_page(vec![carry.clone()])),
            (WAVE_ISSUES, wave_page(vec![carry.clone()])),
            (WAVE_ISSUES, wave_page(vec![carry.clone(), wave_issue(2)])),
            (WAVE_ISSUES, wave_page(vec![carry, wave_issue(2)])),
        ],
        vec![json!({"data":{"r0":{"i1":open_node(json!([comment])), "i2":open_node(json!([]))}}})],
    );
    let mut app = App::new(
        &config,
        Store::memory()?,
        Some(7),
        Freshness::Default,
        Utc::now(),
    )?;
    app.github_token = Some(Some("test".into()));
    app.gateway = Arc::new(Gateway::with_transport(7, HostPolicy::default(), fake)?);
    app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
    let new = &["--new-since-last", "--max-applicants", "0"];
    for selector in ["1", "current"] {
        assert_eq!(wave_query(&mut app, selector, new)?.data, json!([]));
    }
    let all = wave_query(
        &mut app,
        "current",
        &["--full", "--all", "--max-applicants", "0"],
    )?;
    assert!(!all.meta.partial, "{:?}", all.meta.warnings);
    assert_eq!(all.meta.applicants_wave.unwrap().number, 2);
    let carry = all
        .data
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["gitHubIssueNumber"] == 1)
        .unwrap();
    assert_eq!(carry["github"]["applications"]["count"], 1);
    assert_eq!(carry["github"]["wave_applications"]["count"], 0);
    assert_eq!(
        carry["apply_url"],
        format!("{}/apply", carry["wave_url"].as_str().unwrap())
    );
    assert_eq!(app.gateway.metrics().requests, 7);
    app.freshness = Freshness::Offline;
    let page = wave_query(
        &mut app,
        "2",
        &["--limit", "1", "--page", "2", "--max-applicants", "0"],
    )?;
    assert_eq!(page.data.as_array().unwrap().len(), 1);
    let group = wave_query(
        &mut app,
        "1",
        &["--group-by", "repo", "--max-applicants", "0"],
    )?;
    assert_eq!(group.data[0]["issues"], 1);
    let plan = wave_query(&mut app, "current", &["--explain", "--max-applicants", "0"])?;
    assert_eq!(plan.data["next_run"]["github"]["requests"], 0);
    for selector in ["1", "2"] {
        let found = wave_query(&mut app, selector, new)?;
        assert!(found.changed);
        assert_eq!(found.data[0]["gitHubIssueNumber"], 2);
    }
    assert!(!wave_query(&mut app, "current", new)?.changed);
    let annotated = wave_query(&mut app, "1", &["--all"])?;
    assert_eq!(annotated.data.as_array().unwrap().len(), 2);
    assert!(!annotated.meta.partial);
    app.now = "2100-01-01T00:00:00Z".parse()?;
    assert!(wave_query(&mut app, "current", &[])
        .err()
        .unwrap()
        .to_string()
        .contains("no wave is active"));
    assert_eq!(app.gateway.metrics().requests, 7);
    Ok(())
}

#[test]
fn an_unread_schedule_is_not_a_gap_between_waves() {
    let config = Config::default();
    let mut app = app(
        &config,
        Some("test"),
        FakeGitHub::new(
            vec![(WAVE_PROGRAM, json!({"id":"program-id", "slug":"stellar"}))],
            vec![],
        ),
    );
    for (mode, reason) in [
        (Freshness::Default, "request budget"),
        (Freshness::Offline, "no cached waves"),
    ] {
        app.freshness = mode;
        let error = wave_query(&mut app, "current", &[]).err().unwrap();
        assert!(error.to_string().contains(reason), "{error}");
        assert!(error.downcast_ref::<UsageError>().is_none());
    }
    assert_eq!(app.gateway.metrics().requests, 1);
}

#[test]
fn explain_accounts_for_schedule_reads_and_the_next_runs_full_budget() -> Result<()> {
    let config = Config::default();
    for freshness in [Freshness::Default, Freshness::Fresh] {
        let fake = FakeGitHub::new(
            vec![
                (WAVE_PROGRAM, json!({"id":"program-id", "slug":"stellar"})),
                (
                    "https://wave-api.drips.network/api/wave-programs/program-id/waves",
                    wave_page(vec![
                        json!({"id":"w1","waveNumber":1,"startDate":"2020-01-01T00:00:00Z","endDate":"2021-01-01T00:00:00Z"}),
                    ]),
                ),
                (WAVE_ISSUES, wave_page(vec![wave_issue(1)])),
            ],
            vec![],
        );
        let mut app = App::new(&config, Store::memory()?, Some(3), freshness, Utc::now())?;
        app.github_token = Some(Some("test".into()));
        app.gateway = Arc::new(Gateway::with_transport(3, HostPolicy::default(), fake)?);
        app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
        let plan = wave_query(&mut app, "1", &["--explain", "--max-applicants", "0"])?;
        assert_eq!(app.gateway.metrics().requests, 3);
        assert_eq!(plan.data["measured"]["requests"], 3);
        assert_eq!(plan.data["measured"]["program"], true);
        assert_eq!(plan.data["measured"]["schedule"], true);
        let next = &plan.data["next_run"];
        let forced = u64::from(freshness == Freshness::Fresh);
        assert_eq!(next["schedule"], forced);
        assert_eq!(next["requests"], 1 + 2 * forced);
        assert_eq!(plan.data["page_budget"], 3 - 2 * forced);
    }
    Ok(())
}

#[test]
fn wave_history_requires_github_and_a_positive_wave_or_current() {
    for flags in [
        &["issues", "--applicants-wave", "current"][..],
        &["issues", "--github", "--applicants-wave", "0"],
        &["issues", "--github", "--applicants-wave", "last"],
    ] {
        assert!(Cli::try_parse_from(["dwave"].into_iter().chain(flags.iter().copied())).is_err());
    }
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
fn wave_candidates_agree_across_refresh_modes_and_applicant_limits() -> Result<()> {
    let config = Config::default();
    let schedule = wave_page(vec![json!({
        "id":"current", "waveNumber":2, "startDate":"2021-01-01T00:00:00Z",
        "endDate":"2100-01-01T00:00:00Z"
    })]);
    let candidate = |n| {
        let mut row = wave_issue(n);
        row["assignedApplicant"] = Value::Null;
        row["prLink"] = Value::Null;
        row["updatedAt"] = json!("2025-01-01T00:00:00Z");
        row
    };
    let mut carry = candidate(1);
    carry["createdAt"] = json!("2020-01-01T00:00:00Z");
    carry["completedAt"] = Value::Null;
    let narrow = wave_page(vec![carry, candidate(2), candidate(3), candidate(4)]);
    let mut settled = candidate(5);
    settled["pointsEarned"] = json!(0);
    let mut broad = narrow["data"].as_array().unwrap().clone();
    broad.push(settled);
    let mut repo = json!({});
    for number in 1..=4 {
        let comments = (1..number)
            .map(|i| {
                json!({
                    "createdAt":"2025-01-01T00:00:00Z", "body":"has applied to work on this issue",
                    "author":{"__typename":"User", "login":format!("user-{i}")}
                })
            })
            .collect();
        repo[format!("i{number}")] = open_node(Value::Array(comments));
    }
    let fake = FakeGitHub::new(
        vec![
            (WAVE_PROGRAM, json!({"id":"program-id", "slug":"stellar"})),
            (
                "https://wave-api.drips.network/api/wave-programs/program-id/waves",
                schedule,
            ),
            (WAVE_ISSUES, narrow.clone()),
            (WAVE_ISSUES, narrow.clone()),
            (WAVE_ISSUES, wave_page(vec![candidate(6)])),
            (WAVE_ISSUES, wave_page(broad)),
            (WAVE_ISSUES, narrow.clone()),
            (WAVE_ISSUES, narrow),
        ],
        vec![
            json!({"data":{"r0":repo}}),
            json!({"data":{"r0":{"i5":open_node(json!([]))}}}),
        ],
    );
    let mut app = App::new(
        &config,
        Store::memory()?,
        Some(9),
        Freshness::Default,
        Utc::now(),
    )?;
    app.github_token = Some(Some("test".into()));
    app.gateway = Arc::new(Gateway::with_transport(9, HostPolicy::default(), fake)?);
    app.source = HttpWaveSource::new(Arc::clone(&app.gateway));

    // Expire only the listing. Every pass sees the same GitHub and schedule data.
    app.engine_config.listing_ttl = Duration::ZERO;
    let flags = ["--unassigned", "--no-pr", "--all"];
    for (mode, requests) in [("cold", 5), ("incremental", 7), ("full", 9)] {
        app.freshness = Freshness::Default;
        let mut args = flags.to_vec();
        if mode == "full" {
            args.push("--full");
        }
        let online = wave_query(&mut app, "current", &args)?;
        assert!(!online.meta.partial, "{:?}", online.meta.warnings);
        app.freshness = Freshness::Offline;
        for (cap, expected) in [
            (Some("0"), vec!["wave-1"]),
            (Some("1"), vec!["wave-1", "wave-2"]),
            (Some("2"), vec!["wave-1", "wave-2", "wave-3"]),
            (None, vec!["wave-1", "wave-2", "wave-3", "wave-4"]),
        ] {
            let mut args = flags.to_vec();
            if let Some(max) = cap {
                args.extend(["--max-applicants", max]);
            }
            let offline = wave_query(&mut app, "current", &args)?;
            assert!(!offline.meta.partial, "{:?}", offline.meta.warnings);
            if cap.is_none() {
                assert_eq!(offline.data, online.data);
            }
            let rows = offline.data.as_array().unwrap();
            assert!(rows.iter().all(|row| row["github"]["available"] == true));
            let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            assert_eq!(ids, expected, "{mode} cap {cap:?}");
        }
        assert_eq!(app.gateway.metrics().requests, requests);
    }
    Ok(())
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
                max: Some(0),
                wave: None,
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
                max: Some(0),
                wave: None,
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
                Some(ApplicantFilter {
                    max: Some(0),
                    wave: None,
                    available,
                }),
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
                    max: Some(1),
                    wave: None,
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
