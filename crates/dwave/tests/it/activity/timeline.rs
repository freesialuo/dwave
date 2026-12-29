use super::{event, history, issue, Fixture, REPO};
use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use std::process::Output;
use wave_core::{
    applied::{cache_applications, cache_comment_check, Application},
    github::activity::cache_activity,
    store::Store,
};

const LOGIN: &str = "alice";
const START: &str = "2020-01-01T00:00:00Z";
const END: &str = "2020-01-08T00:00:00Z";
const FIRST_URL: &str = "https://github.com/org/project/issues/1";
const COMMENT_MARKER: &str = "synthetic raw comment body";

fn application(repo: &str, number: u64, assignees: &[&str]) -> Application {
    Application {
        repo: repo.into(),
        number,
        title: format!("Application {number}"),
        state: "open".into(),
        assignees: assignees.iter().map(|login| (*login).into()).collect(),
        url: Some(format!("https://github.com/{repo}/issues/{number}")),
        updated_at: Some("2020-01-09T05:00:00Z".parse().unwrap()),
        applied_at: None,
    }
}

fn seed_search(
    store: &Store,
    rows: &[(Application, DateTime<Utc>)],
    now: DateTime<Utc>,
) -> Result<()> {
    let applications: Vec<_> = rows.iter().map(|(app, _)| app.clone()).collect();
    cache_applications(store, LOGIN, &applications, now)?;
    for (app, at) in rows {
        cache_comment_check(store, LOGIN, &app.repo, app.number, Some(*at), now)?;
    }
    Ok(())
}

fn run(fixture: &Fixture, args: &[&str]) -> Output {
    fixture
        .command()
        .args([
            "--offline",
            "applied",
            "--program",
            "stellar",
            "--user",
            LOGIN,
        ])
        .args(args)
        .output()
        .unwrap()
}

fn read(output: &Output, code: i32) -> Result<Value> {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["schema"], "dwave/v1");
    assert_eq!(report["meta"]["requests"], 0);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(COMMENT_MARKER));
    Ok(report)
}

fn observed_event(kind: &str, assignee: &str, at: &str, actor: &str) -> Value {
    let mut row = event(kind, assignee, at);
    row["actor"] = json!({"login": actor, "__typename": "User"});
    row
}

fn node(
    events: Vec<Value>,
    applications: &[(&str, &str)],
    current: &[&str],
    issue_url: &str,
) -> Value {
    let mut value = history(events, &[]);
    value["url"] = json!(issue_url);
    value["state"] = json!("OPEN");
    value["assignees"] = json!({
        "nodes": current.iter().map(|login| json!({"login": login})).collect::<Vec<_>>(),
        "pageInfo": {"hasNextPage": false}
    });
    value["comments"]["nodes"] = json!(applications
        .iter()
        .enumerate()
        .map(|(index, (login, at))| json!({
            "author": {"login": login, "__typename": "User"},
            "body": format!("{login} has applied to work on this issue\n\n{COMMENT_MARKER}"),
            "createdAt": at,
            "url": format!("{issue_url}#issuecomment-{}", index + 1)
        }))
        .collect::<Vec<_>>());
    value
}

#[test]
fn timeline_requires_wave_and_rejects_changes_mode() -> Result<()> {
    let (fixture, _) = Fixture::seed(None)?;
    for (args, flag) in [
        (&["--timeline"][..], "--wave"),
        (&["--timeline", "--wave", "1", "--changes"][..], "--changes"),
    ] {
        let output = run(&fixture, args);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(flag),
            "{output:?}"
        );
    }
    Ok(())
}

#[test]
fn shows_wave_history_and_coverage_without_offline_requests() -> Result<()> {
    let (fixture, store) = Fixture::seed(None)?;
    let now = Utc::now();
    let start = START.parse()?;
    seed_search(
        &store,
        &[
            (application(REPO, 1, &["dana"]), start),
            (application(REPO, 2, &[LOGIN]), start),
            (application(REPO, 3, &[]), END.parse()?),
            (application("other/project", 1, &[]), start),
        ],
        now,
    )?;
    let second = "2020-01-01T01:00:00Z";
    let first_assignment = "2020-01-02T00:00:00Z";
    let later = "2020-01-03T10:00:00Z";
    let revoked = "2020-01-04T00:00:00Z";
    let reassigned = "2020-01-06T00:00:00Z";
    let first = node(
        vec![
            observed_event("AssignedEvent", "bob", first_assignment, "maintainer"),
            observed_event("UnassignedEvent", "bob", revoked, "reviewer"),
            observed_event("AssignedEvent", "carol", reassigned, "maintainer"),
            observed_event("UnassignedEvent", "carol", END, "reviewer"),
            observed_event("AssignedEvent", "dana", END, "reviewer"),
        ],
        &[
            ("Alice", START),
            ("ALICE", second),
            ("bob", "2020-01-01T02:00:00Z"),
            ("carol", later),
            ("dana", later),
            ("erin", END),
        ],
        &["dana"],
        FIRST_URL,
    );
    cache_activity(&store, REPO, 1, &first, now)?;
    let mut truncated = node(
        vec![observed_event(
            "AssignedEvent",
            LOGIN,
            first_assignment,
            "maintainer",
        )],
        &[(LOGIN, second)],
        &[LOGIN],
        "https://github.com/org/project/issues/2",
    );
    truncated["comments"]["pageInfo"]["hasPreviousPage"] = json!(true);
    truncated["timelineItems"]["pageInfo"]["hasPreviousPage"] = json!(true);
    cache_activity(&store, REPO, 2, &truncated, now)?;

    let report = read(&run(&fixture, &["--wave", "1", "--timeline", "--json"]), 0)?;
    assert_eq!(report["meta"]["partial"], true);
    assert_eq!(report["meta"]["applications"]["login"], LOGIN);
    assert_eq!(report["meta"]["applications"]["wave_number"], 1);
    let rows = report["data"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{report}");
    let row = |repo: &str, number: u64| {
        rows.iter()
            .find(|row| row["repo"] == repo && row["number"] == number)
            .unwrap()
    };
    let full = row(REPO, 1);
    assert_eq!(full["partial"], false, "{full}");
    assert_eq!(full["issue_url"], FIRST_URL);
    assert_eq!(full["applied_at"], START);
    let applications = full["applications"].as_array().unwrap();
    assert_eq!(applications.len(), 5, "{full}");
    assert_eq!(applications[0]["at"], START);
    assert_eq!(
        applications[0]["url"],
        format!("{FIRST_URL}#issuecomment-1")
    );
    assert_eq!(applications[1]["at"], second);
    assert_eq!(full["wave_end_assignees"], json!(["carol"]));
    assert_eq!(full["current_assignees"], json!(["dana"]));
    let events = full["events"].as_array().unwrap();
    assert_eq!(events.len(), 3, "{full}");
    for (event, (kind, login, at, actor)) in events.iter().zip([
        ("assigned", "bob", first_assignment, "maintainer"),
        ("unassigned", "bob", revoked, "reviewer"),
        ("assigned", "carol", reassigned, "maintainer"),
    ]) {
        assert_eq!(event["kind"], kind);
        assert_eq!(event["at"], at);
        assert_eq!(event["assignee"], login);
        assert_eq!(event["actor"], actor);
    }
    assert_eq!(events[0]["visible_applicant_count"], 2);
    assert_eq!(events[0]["selected_user_position"], 1);
    assert_eq!(events[0]["assignee_position"], 2);
    assert_eq!(events[2]["visible_applicant_count"], 4);
    assert_eq!(events[2]["selected_user_position"], 1);
    assert!(events[2]["assignee_position"].is_null(), "{full}");

    let truncated = row(REPO, 2);
    assert_eq!(truncated["partial"], true);
    assert_eq!(truncated["applied_at"], START);
    assert_eq!(truncated["timeline_complete"], false);
    assert_eq!(truncated["applications_complete"], false);
    assert_eq!(truncated["events"][0]["at"], first_assignment);
    assert!(truncated["events"][0]["selected_user_position"].is_null());
    assert!(truncated["wave_end_assignees"].is_null());
    let missing = row("other/project", 1);
    assert_eq!(missing["partial"], true);
    assert!(missing["observed_at"].is_null());
    assert_eq!(missing["events"], json!([]));

    let ndjson = run(&fixture, &["--wave", "1", "--timeline", "--ndjson"]);
    assert!(ndjson.status.success(), "{ndjson:?}");
    let ndjson = String::from_utf8(ndjson.stdout)?;
    assert!(!ndjson.contains(COMMENT_MARKER));
    let lines: Vec<Value> = ndjson
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(lines.len(), rows.len());
    for (line, row) in lines.iter().zip(rows) {
        assert_eq!(line["schema"], report["schema"]);
        assert_eq!(line["meta"]["requests"], 0);
        assert_eq!(line["meta"]["partial"], true);
        assert_eq!(line["data"], json!([row]));
    }
    let human = run(&fixture, &["--wave", "1", "--timeline"]);
    assert!(human.status.success(), "{human:?}");
    let human = String::from_utf8(human.stdout)?;
    for value in [
        FIRST_URL,
        "other/project#1",
        "assigned bob by maintainer · applicants 2 · your position 1 · assignee position 2",
        "unassigned bob by reviewer",
        "assigned carol by maintainer · applicants 4 · your position 1 · assignee position -",
        "wave end [\"carol\"] · current [\"dana\"]",
        "incomplete history",
    ] {
        assert!(human.contains(value), "missing {value}: {human}");
    }
    assert!(!human.contains(COMMENT_MARKER));
    Ok(())
}

#[test]
fn timeline_confirms_in_window_applications_from_shared_history() -> Result<()> {
    let (fixture, store) = Fixture::seed(None)?;
    let now = Utc::now();
    let before = "2019-12-30T00:00:00Z";
    let within = "2020-01-02T00:00:00Z";
    cache_applications(
        &store,
        LOGIN,
        &[application(REPO, 1, &[]), application(REPO, 2, &[])],
        now,
    )?;
    // The direct check for the first issue only knows its first application.
    // The second issue has a shared history and no direct check at all.
    cache_comment_check(&store, LOGIN, REPO, 1, Some(before.parse()?), now)?;
    for (number, dates) in [
        (1, vec![(LOGIN, before), (LOGIN, within)]),
        (2, vec![(LOGIN, within)]),
    ] {
        let url = format!("https://github.com/{REPO}/issues/{number}");
        cache_activity(&store, REPO, number, &node(vec![], &dates, &[], &url), now)?;
    }

    let report = read(&run(&fixture, &["--wave", "1", "--timeline", "--json"]), 0)?;
    assert_eq!(report["meta"]["partial"], false, "{report}");
    let rows = report["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{report}");
    for (number, row) in (1..=2).zip(rows) {
        assert_eq!(row["number"], number);
        assert_eq!(row["applied_at"], within);
        let applications = row["applications"].as_array().unwrap();
        assert_eq!(applications.len(), 1, "{row}");
        assert_eq!(applications[0]["at"], within);
    }
    for flags in [&[][..], &["--reconcile"][..]] {
        let mut args = vec!["--wave", "1", "--json"];
        args.extend(flags);
        let ordinary = read(&run(&fixture, &args), 0)?;
        let records = ordinary["data"].as_array().unwrap();
        assert_eq!(records.len(), 2, "{ordinary}");
        assert!(records.iter().all(|row| row["applied_at"] == within));
    }
    let report = read(&run(&fixture, &["--wave", "1", "--summary", "--json"]), 0)?;
    assert_eq!(
        report["data"].as_array().unwrap().last().unwrap()["applications"],
        2
    );
    Ok(())
}

#[test]
fn timeline_does_not_consume_pending_assignment_changes() -> Result<()> {
    let mut row = issue("tracked", 1, "open");
    row["assignedApplicant"] = Value::Null;
    row["assignees"] = json!([]);
    row["excludedFromPendingApplicationLimit"] = json!(false);
    let (fixture, mut store) = Fixture::seed(Some(vec![row.clone()]))?;
    let now = Utc::now();
    let applied_at = now - TimeDelta::hours(1);
    seed_search(&store, &[(application(REPO, 1, &[]), applied_at)], now)?;
    let changes = |code| {
        read(
            &run(&fixture, &["--wave", "2", "--changes", "--json"]),
            code,
        )
    };
    let first = changes(0)?;
    assert_eq!(first["meta"]["applications"]["changes"]["seeded"], true);
    assert_eq!(first["data"], json!([]));

    row["assignedApplicant"] = json!(LOGIN);
    row["assignees"] = json!([LOGIN]);
    let now = Utc::now();
    store.upsert_issue(&row, now)?;
    seed_search(&store, &[(application(REPO, 1, &[LOGIN]), applied_at)], now)?;
    let history = node(
        vec![observed_event(
            "AssignedEvent",
            LOGIN,
            &now.to_rfc3339(),
            "maintainer",
        )],
        &[(LOGIN, &applied_at.to_rfc3339())],
        &[LOGIN],
        FIRST_URL,
    );
    cache_activity(&store, REPO, 1, &history, now)?;
    let timeline = read(&run(&fixture, &["--wave", "2", "--timeline", "--json"]), 0)?;
    assert_eq!(timeline["meta"]["partial"], false, "{timeline}");
    assert!(timeline["data"][0]["wave_end_assignees"].is_null());
    assert_eq!(timeline["data"][0]["events"][0]["assignee"], LOGIN);

    read(&run(&fixture, &["--wave", "2", "--summary", "--json"]), 0)?;
    assert_eq!(changes(10)?["data"][0]["type"], "assigned_to_you");
    assert_eq!(changes(0)?["data"], json!([]));
    Ok(())
}

#[test]
fn timeline_keeps_a_confirmed_application_newer_than_the_history() -> Result<()> {
    let (fixture, store) = Fixture::seed(None)?;
    let now = Utc::now();
    let applied_at = DateTime::from_timestamp(now.timestamp() - 60, 0).unwrap();
    let mut app = application(REPO, 1, &[]);
    app.updated_at = Some(applied_at);
    seed_search(&store, &[(app, applied_at)], now)?;
    cache_activity(
        &store,
        REPO,
        1,
        &node(vec![], &[], &[], FIRST_URL),
        now - TimeDelta::minutes(2),
    )?;

    let report = read(&run(&fixture, &["--wave", "2", "--timeline", "--json"]), 0)?;
    assert_eq!(
        report["data"][0]["applied_at"],
        json!(applied_at),
        "{report}"
    );
    assert_eq!(report["data"][0]["partial"], true);
    assert_eq!(report["data"][0]["applications_complete"], false);
    assert_eq!(report["meta"]["partial"], true);
    assert!(!report["meta"]["warnings"].as_array().unwrap().is_empty());
    Ok(())
}

#[test]
fn timeline_marks_a_search_from_before_wave_end_incomplete() -> Result<()> {
    let (fixture, store) = Fixture::seed(None)?;
    cache_applications(&store, LOGIN, &[], Utc::now() - TimeDelta::minutes(1))?;
    let report = read(&run(&fixture, &["--wave", "5", "--timeline", "--json"]), 0)?;
    assert_eq!(report["data"], json!([]));
    assert_eq!(report["meta"]["partial"], true, "{report}");
    assert!(!report["meta"]["warnings"].as_array().unwrap().is_empty());
    Ok(())
}
