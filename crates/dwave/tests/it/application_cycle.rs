//! An offline application cycle with more history than active slots.

use anyhow::Result;
use chrono::{TimeDelta, Utc};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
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
    store.upsert_issue(
        &json!({
            "id": format!("{}-{}", app.repo, app.number), "waveProgramId": "program",
            "repo": {"gitHubRepoFullName": app.repo}, "gitHubIssueNumber": app.number,
            "state": app.state, "assignedApplicant": owner, "assignees": [],
            "excludedFromPendingApplicationLimit": false
        }),
        Utc::now(),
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
    let out = Command::new(env!("CARGO_BIN_EXE_dwave"))
        .current_dir(root)
        .env("DWAVE_DB", root.join("cache.db"))
        .env("DWAVE_CONFIG", root.join("config.toml"))
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env("PATH", root)
        .args(["--offline", "applied", "--user", LOGIN, "--wave", "current"])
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

#[test]
fn a_full_wave_reports_each_issue_even_when_remaining_never_changes() -> Result<()> {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "cycle-{}-{}",
        std::process::id(),
        Utc::now().timestamp_micros()
    ));
    fs::create_dir_all(&root)?;
    let mut store = Store::open(root.join("cache.db"))?;
    let mut engine = Engine::new(&mut store, &Schedule, EngineConfig::default());
    engine.program("stellar", Freshness::Default)?;
    engine.waves("program", Freshness::Default)?;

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
