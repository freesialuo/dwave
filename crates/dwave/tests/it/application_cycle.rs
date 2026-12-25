//! An offline application cycle with more history than active slots.

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use wave_core::{
    applied::{cache_applications, cache_comment_check, Application},
    engine::{Engine, EngineConfig, Freshness},
    source::{Page, RemoteQuery, WaveSource},
    store::Store,
};

const LOGIN: &str = "fixture-user";

struct Schedule;

impl WaveSource for Schedule {
    fn program(&self, slug: &str) -> Result<Value> {
        Ok(json!({"id": "program", "slug": slug}))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
        let now = Utc::now();
        Ok(vec![json!({
            "waveNumber": 7, "status": "active",
            "startDate": now - TimeDelta::days(1), "endDate": now + TimeDelta::days(1)
        })])
    }

    fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> Result<Page<Value>> {
        unreachable!()
    }

    fn issue(&self, _: &str) -> Result<Option<Value>> {
        unreachable!()
    }
}

fn wave_issue(store: &mut Store, app: &Application, owner: Option<&str>) -> Result<()> {
    wave_issue_at(store, app, owner, Utc::now())
}

fn wave_issue_at(
    store: &mut Store,
    app: &Application,
    owner: Option<&str>,
    fetched_at: DateTime<Utc>,
) -> Result<()> {
    store.upsert_issue(
        &json!({
            "id": format!("{}-{}", app.repo, app.number), "waveProgramId": "program",
            "repo": {"gitHubRepoFullName": app.repo}, "gitHubIssueNumber": app.number,
            "state": app.state, "assignedApplicant": owner, "assignees": [],
            "excludedFromPendingApplicationLimit": false
        }),
        fetched_at,
    )
}

fn application(store: &mut Store, repo: &str, number: u64, state: &str) -> Result<Application> {
    let now = Utc::now();
    let app = Application {
        repo: repo.into(),
        number,
        title: format!("Issue {number}"),
        state: state.into(),
        assignees: vec![],
        url: Some(format!("https://github.com/{repo}/issues/{number}")),
        updated_at: Some(now),
        applied_at: None,
    };
    cache_comment_check(store, LOGIN, repo, number, Some(now), now)?;
    wave_issue(store, &app, None)?;
    Ok(app)
}

fn run(root: &Path, flags: &[&str], code: i32) -> Result<String> {
    let mut args = vec!["--offline"];
    args.extend(flags);
    run_online(root, &args, code)
}

/// Without `--offline`. The caller must leave no request to make.
fn run_online(root: &Path, flags: &[&str], code: i32) -> Result<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_dwave"))
        .current_dir(root)
        .env("DWAVE_DB", root.join("cache.db"))
        .env("DWAVE_CONFIG", root.join("config.toml"))
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env("PATH", root)
        .args(["applied", "--user", LOGIN, "--wave", "current"])
        .args(flags)
        .output()?;
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    Ok(String::from_utf8(out.stdout)?)
}

fn changes(root: &Path, code: i32) -> Result<Value> {
    let report: Value = serde_json::from_str(&run(root, &["--changes", "--json"], code)?)?;
    assert_eq!(report["meta"]["requests"], 0);
    assert_eq!(
        report["meta"]["applications"]["changes"]["complete"],
        code != 1
    );
    let slots = &report["meta"]["applications"]["slots"];
    if code == 1 {
        assert_eq!(report["meta"]["partial"], true);
        assert!(slots["remaining"].is_null());
    } else {
        assert_eq!(report["meta"]["partial"], false);
        assert_eq!(slots["occupied"], 15);
        assert_eq!(slots["remaining"], 0);
    }
    Ok(report)
}

fn fixture(name: &str) -> Result<(PathBuf, Store)> {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{name}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_micros()
    ));
    fs::create_dir_all(&root)?;
    let mut store = Store::open(root.join("cache.db"))?;
    let mut engine = Engine::new(&mut store, &Schedule, EngineConfig::default());
    engine.program("stellar", Freshness::Default)?;
    engine.waves("program", Freshness::Default)?;
    Ok((root, store))
}

#[test]
fn a_full_wave_reports_each_issue_even_when_remaining_never_changes() -> Result<()> {
    let (root, mut store) = fixture("cycle")?;

    // Three open and twelve closed applications per organization.
    let mut apps = Vec::new();
    let repos = ["a/one", "b/two", "c/three", "d/four", "e/five"];
    // Reserve #16 for the newly observed application.
    for (number, repo) in (1..=15).chain(17..=76).zip(repos.into_iter().cycle()) {
        let state = if number <= 15 { "open" } else { "closed" };
        apps.push(application(&mut store, repo, number, state)?);
    }
    cache_applications(&store, LOGIN, &apps, Utc::now())?;
    let scan = |code| changes(&root, code);
    let seed = scan(0)?;
    assert_eq!(seed["meta"]["applications"]["applications"], 75);
    assert_eq!(seed["data"], json!([]));

    apps[0].assignees.push(LOGIN.into());
    wave_issue(&mut store, &apps[0], Some(LOGIN))?;
    cache_applications(&store, LOGIN, &apps, Utc::now())?;
    // Neither contributor nor maintainer reports consume the pending assignment.
    for args in [
        &["repo", "inspect", "a/one"][..],
        &["issues", "--repo", "a/one", "--classify"],
        &["repos", "--repo", "a/one", "--triage", "--wave", "current"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&root)
            .env("DWAVE_DB", root.join("cache.db"))
            .env("DWAVE_CONFIG", root.join("config.toml"))
            .args(["--offline", "--json"])
            .args(args)
            .output()?;
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["meta"]["requests"], 0);
    }
    let assigned = scan(10)?;
    assert_eq!(assigned["data"].as_array().unwrap().len(), 1);
    assert_eq!(assigned["data"][0]["type"], "assigned_to_you");
    assert_eq!(assigned["data"][0]["number"], 1);

    // Wave and GitHub disagree. Keep the previous owner.
    wave_issue(&mut store, &apps[0], Some("other"))?;
    assert_eq!(scan(1)?["data"], json!([]));
    assert!(run(&root, &["--changes"], 1)?.contains("Incomplete evidence"));
    apps[0].assignees.clear();
    wave_issue(&mut store, &apps[0], None)?;
    cache_applications(&store, LOGIN, &apps, Utc::now())?;
    let lost = scan(10)?;
    assert_eq!(lost["data"].as_array().unwrap().len(), 1);
    let event = &lost["data"][0];
    assert_eq!(event["number"], 1);
    assert_eq!(event["type"], "unassigned");
    assert_eq!(event["from"], "mine");
    assert_eq!(event["to"], "unassigned");
    assert_eq!(scan(0)?["data"], json!([]));

    apps[2].assignees.push("other".into());
    wave_issue(&mut store, &apps[2], Some("other"))?;
    apps.push(application(&mut store, "a/one", 16, "open")?);
    cache_applications(&store, LOGIN, &apps, Utc::now())?;

    // The ordinary list sees all 76 applications without consuming changes.
    let list: Value = serde_json::from_str(&run(&root, &["--json"], 0)?)?;
    assert_eq!(list["meta"]["requests"], 0);
    assert_eq!(list["data"].as_array().unwrap().len(), 76);
    let report = scan(10)?;
    let events: Vec<_> = report["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            json!([
                event["repo"],
                event["number"],
                event["type"],
                event["from"],
                event["to"]
            ])
        })
        .collect();
    assert_eq!(
        events,
        [
            json!(["a/one", 16, "first_observed_occupied", null, true]),
            json!(["c/three", 3, "assigned_elsewhere", "unassigned", "other"]),
            json!(["c/three", 3, "slot_released", true, false]),
        ]
    );
    cache_applications(&store, LOGIN, &apps[1..], Utc::now())?;
    let gap = scan(1)?;
    assert_eq!(gap["data"], json!([]));
    assert!(gap["meta"]["warnings"].to_string().contains("--db"));
    cache_applications(&store, LOGIN, &apps, Utc::now())?;
    assert_eq!(scan(0)?["data"], json!([]));
    assert!(run(&root, &["--changes"], 0)?.contains("No changes."));
    Ok(())
}

/// One scan with every output format, and its `gaps`. Budget 1 is too small
/// for any Wave lookup, so an expired record is kept without a request.
fn gaps(root: &Path, code: i32) -> Result<(Value, Value)> {
    let report: Value = serde_json::from_str(&run_online(
        root,
        &["--changes", "--json", "--max-requests", "1"],
        code,
    )?)?;
    assert_eq!(report["meta"]["requests"], 0);
    let gaps = report["meta"]["applications"]["changes"]["gaps"].clone();
    Ok((report, gaps))
}

#[test]
fn gaps_name_each_unchecked_application_without_hiding_or_replaying_changes() -> Result<()> {
    let (root, mut store) = fixture("gaps")?;
    let now = Utc::now();
    let a = application(&mut store, "Org/a", 1, "open")?;
    let b = Application {
        repo: "Org/b".into(),
        number: 2,
        ..a.clone()
    };
    cache_comment_check(&store, LOGIN, &b.repo, b.number, Some(now), now)?;
    wave_issue_at(&mut store, &b, None, now - TimeDelta::hours(1))?;
    let mut apps = vec![a, b, application(&mut store, "Org/c", 3, "open")?];
    cache_applications(&store, LOGIN, &apps, now)?;
    // The first check still trusts B's record. Later ones do not.
    let config = root.join("config.toml");
    fs::write(&config, "issue_ttl = '2h'")?;
    let (seed, none) = gaps(&root, 0)?;
    assert_eq!(seed["meta"]["applications"]["changes"]["seeded"], true);
    assert!(none.is_null());

    // A is missing, B keeps an expired record and C is assigned.
    apps[2].assignees.push(LOGIN.into());
    wave_issue(&mut store, &apps[2], Some(LOGIN))?;
    fs::write(&config, "")?;
    cache_applications(&store, LOGIN, &apps[1..], Utc::now())?;
    let expected = json!([
        {"repo":"org/a", "number":1, "reason":"missing_from_scan"},
        {"repo":"Org/b", "number":2, "reason":"cached_fallback", "cause":"skipped_budget"},
    ]);
    let (report, found) = gaps(&root, 10)?;
    assert_eq!(found, expected);
    assert_eq!(report["meta"]["partial"], true);
    let summary = &report["meta"]["applications"];
    assert_eq!(summary["changes"]["complete"], false);
    assert!(summary["slots"]["remaining"].is_null());
    assert!(summary["changes"]["pending"].is_null());
    let events = report["data"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "assigned_to_you");
    assert_eq!(events[0]["number"], 3);

    // The gaps persist without events in every format.
    let flags = |format| ["--changes", "--max-requests", "1", format];
    let line = run_online(&root, &flags("--ndjson"), 1)?;
    assert_eq!(line.lines().count(), 1);
    let line: Value = serde_json::from_str(&line)?;
    assert_eq!(line["data"], json!([]));
    assert_eq!(line["meta"]["applications"]["changes"]["gaps"], expected);
    let text = run_online(&root, &flags("--no-color"), 1)?;
    assert!(text.contains("No confirmed changes. Incomplete evidence."));
    assert!(
        text.ends_with(
            "  org/a#1  missing from scan\n  Org/b#2  cached fallback (skipped budget)\n"
        ),
        "{text}"
    );

    // Restored evidence clears them without replaying the assignment.
    wave_issue(&mut store, &apps[1], None)?;
    cache_applications(&store, LOGIN, &apps, Utc::now())?;
    let (report, found) = gaps(&root, 0)?;
    assert!(found.is_null());
    assert_eq!(report["data"], json!([]));
    assert_eq!(report["meta"]["partial"], false);
    Ok(())
}

#[test]
fn undated_unavailable_and_missing_applications_are_separate_gaps() -> Result<()> {
    let (root, mut store) = fixture("gap-reasons")?;
    let mut apps = vec![
        application(&mut store, "org/a", 10, "open")?,
        application(&mut store, "org/a", 2, "open")?,
    ];
    cache_applications(&store, LOGIN, &apps, Utc::now())?;
    gaps(&root, 0)?;

    let unread = |number| Application {
        number,
        ..apps[0].clone()
    };
    let undated = unread(3);
    let unavailable = unread(4);
    wave_issue(&mut store, &undated, None)?;
    let now = Utc::now();
    cache_comment_check(&store, LOGIN, "org/a", 4, Some(now), now)?;
    apps.extend([unavailable, undated]);
    let expected = json!([
        {"repo":"org/a", "number":2, "reason":"missing_from_scan"},
        {"repo":"org/a", "number":3, "reason":"undated_application"},
        {"repo":"org/a", "number":4, "reason":"wave_details_unavailable", "cause":"skipped_offline"},
    ]);
    let scan = |apps: &[Application], at| -> Result<Value> {
        cache_applications(&store, LOGIN, apps, at)?;
        let report = changes(&root, 1)?;
        assert_eq!(report["data"], json!([]));
        Ok(report["meta"]["applications"]["changes"]["gaps"].clone())
    };
    apps.remove(1);
    assert_eq!(scan(&apps, now)?, expected);
    // An expired search compares nothing but still names the same gaps.
    let old = now - TimeDelta::hours(3);
    assert_eq!(scan(&apps, old)?, expected);
    Ok(())
}
