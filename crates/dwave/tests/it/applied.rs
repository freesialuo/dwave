//! `dwave applied`, `issues --exclude-applied`, and `watch list --applied`
//! against a cache seeded with made-up GitHub answers. No test reaches the
//! network: every run is offline or makes no request.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::{
    applied::{cache_applications, cache_comment_check, cache_login, Application},
    engine::{Engine, EngineConfig, Freshness, ListingOptions, WaveLookup},
    filter::Filter,
    source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    store::Store,
};

const LOGIN: &str = "fixture-user";

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("applied-{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    /// No test reads the machine's GitHub credentials: there is no token in
    /// the environment and no `gh` to ask for one, unless a test sets one.
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dwave"));
        command
            .current_dir(&self.root)
            .env("DWAVE_CONFIG", self.root.join("config.toml"))
            .env("DWAVE_DB", self.root.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.root);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn store(&self) -> Store {
        Store::open(self.root.join("cache.db")).unwrap()
    }
}

fn envelope(out: &Output, code: i32) -> Value {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let output: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(output["schema"], "dwave/v1");
    assert_eq!(output["meta"]["requests"], 0);
    output
}

fn time(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// Wave issues `org/project#1..=5`, open, unassigned and without a PR,
/// and waves 1 (2026-11) and 2 (2026-12).
#[derive(Default)]
struct Source {
    active: Option<Wave>,
}

fn wave_row(number: u64) -> Value {
    json!({
        "id": format!("wave-issue-{number}"), "state": "open", "title": format!("Issue {number}"),
        "waveProgramId": "stellar-id", "updatedAt": format!("2026-12-{number:02}T00:00:00Z"),
        "points": 100 * number, "prLink": null, "assignedApplicant": null, "assignees": [],
        "gitHubIssueNumber": number,
        "repo": { "id": "project-id", "gitHubRepoFullName": "org/project" },
    })
}

impl WaveSource for Source {
    fn program(&self, slug: &str) -> anyhow::Result<Program> {
        Ok(json!({ "id": format!("{slug}-id"), "slug": slug }))
    }

    fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
        if let Some(active) = &self.active {
            return Ok(vec![active.clone()]);
        }
        Ok(vec![
            json!({"waveNumber": 1, "status": "ended",
                   "startDate": "2026-11-01T00:00:00Z", "endDate": "2026-11-30T00:00:00Z"}),
            json!({"waveNumber": 2, "status": "upcoming",
                   "startDate": "2026-12-01T00:00:00Z", "endDate": "2026-12-31T00:00:00Z"}),
        ])
    }

    fn issues_page(
        &self,
        query: &RemoteQuery,
        cursor: Option<&str>,
    ) -> anyhow::Result<Page<Issue>> {
        assert!(cursor.is_none());
        let data: Vec<_> = (1..=5)
            .rev()
            .map(wave_row)
            .take(query.limit as usize)
            .collect();
        Ok(Page {
            total: Some(5),
            next_cursor: (data.len() < 5).then(|| data.len().to_string()),
            data,
        })
    }

    fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
        anyhow::bail!("fixture has no single-issue endpoint")
    }

    /// The program has one repository, org/project.
    fn program_repos(&self, _: &str, _: &RepoQuery) -> anyhow::Result<Page<Value>> {
        Ok(Page {
            data: vec![
                json!({"id": "record", "repo": {"id": "project-id", "gitHubRepoFullName": "org/project"}}),
            ],
            total: Some(1),
            next_cursor: None,
        })
    }
}

fn application(repo: &str, number: u64, state: &str, assignees: &[&str]) -> Application {
    Application {
        repo: repo.into(),
        number,
        title: format!("Application {number}"),
        state: state.into(),
        assignees: assignees.iter().map(|login| (*login).to_owned()).collect(),
        url: Some(format!("https://github.com/{repo}/issues/{number}")),
        updated_at: Some(time("2026-12-10T00:00:00Z")),
        applied_at: None,
    }
}

/// A cache with the unassigned scope and the wave schedule synced, the
/// token's login, and a search that found four applications: org/project#2
/// (pending), org/project#4 (assigned), other/repo#7 (closed, applied in
/// November), and org/project#5, which the user only commented on.
fn seeded(name: &str) -> Fixture {
    seeded_with_check_at(name, Utc::now())
}

/// [`seeded`], with the comment read of org/project#5 (which found no
/// application) made at `checked`.
fn seeded_with_check_at(name: &str, checked: DateTime<Utc>) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let source = Source::default();
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine
        .list(
            "stellar",
            &Filter {
                assigned: Some(false),
                has_pr: Some(false),
                ..Filter::default()
            },
            ListingOptions {
                sync: true,
                limit: 1,
                ..ListingOptions::default()
            },
        )
        .unwrap();
    engine.waves("stellar-id", Freshness::Default).unwrap();
    let now = Utc::now();
    cache_login(&store, LOGIN, Some("fixture-token"), now).unwrap();
    cache_applications(
        &store,
        LOGIN,
        &[
            application("org/project", 2, "open", &[]),
            application("org/project", 4, "open", &[LOGIN]),
            application("other/repo", 7, "closed", &[]),
            application("org/project", 5, "open", &[]),
        ],
        now,
    )
    .unwrap();
    for (repo, number, at) in [
        ("org/project", 2, Some("2026-12-05T10:00:00Z")),
        ("org/project", 4, Some("2026-12-03T10:00:00Z")),
        ("other/repo", 7, Some("2026-11-10T10:00:00Z")),
        ("org/project", 5, None),
    ] {
        let as_of = if number == 5 { checked } else { now };
        cache_comment_check(&store, LOGIN, repo, number, at.map(time), as_of).unwrap();
    }
    fixture
}

#[test]
fn applied_lists_cached_applications_with_wave_details_and_limits() {
    let fixture = seeded("applied-list");
    let out = envelope(&fixture.run(&["--offline", "--json", "applied"]), 0);
    let rows = out["data"].as_array().unwrap();
    // The issue the user only commented on is not an application.
    let refs: Vec<_> = rows
        .iter()
        .map(|row| format!("{}#{}", row["repo"].as_str().unwrap(), row["number"]))
        .collect();
    assert_eq!(refs, ["org/project#2", "org/project#4", "other/repo#7"]);
    let first = &rows[0];
    assert_eq!(first["status"], "pending");
    assert_eq!(first["org"], "org");
    assert_eq!(first["wave_id"], "wave-issue-2");
    assert_eq!(first["points"], 200);
    assert_eq!(first["points_multiplier"], 1);
    assert_eq!(first["weighted_points"], 200);
    assert_eq!(first["applied_at"], "2026-12-05T10:00:00Z");
    assert_eq!(rows[1]["status"], "assigned");
    assert_eq!(rows[2]["status"], "closed");
    assert_eq!(rows[2]["wave_id"], Value::Null);
    assert_eq!(first["wave_lookup"], "cached");
    assert_eq!(rows[2]["wave_lookup"], "skipped_offline");
    for key in ["points_multiplier", "weighted_points", "points_earned"] {
        assert_eq!(rows[2].get(key), Some(&Value::Null));
    }

    let summary = &out["meta"]["applications"];
    assert_eq!(summary["login"], LOGIN);
    assert_eq!(
        (
            &summary["applications"],
            &summary["pending"],
            &summary["assigned"],
            &summary["closed"]
        ),
        (&json!(3), &json!(1), &json!(1), &json!(1))
    );
    assert_eq!(
        (&summary["pending_limit"], &summary["org_assigned_limit"]),
        (&json!(15), &json!(4))
    );
    assert_eq!(
        summary["orgs"][0],
        json!({"org": "org", "applications": 2, "pending": 1, "assigned": 1, "closed": 0,
               "points": {"earned": null,
                          "assigned": {"points": 400, "weighted_points": 400},
                          "pending": {"points": 200, "weighted_points": 200}}})
    );
    assert_eq!(summary["window"], Value::Null);
    assert_eq!(out["meta"]["partial"], false);

    // The legacy direct check only gives the first application. A complete
    // comment history confirms there were no repeats in the later windows.
    for (repo, number, date) in [
        ("org/project", 4, "2026-12-03T10:00:00Z"),
        ("other/repo", 7, "2026-11-10T10:00:00Z"),
    ] {
        let history = json!({
            "timelineItems": {"nodes": [], "pageInfo": {"hasPreviousPage":false}},
            "comments": {"nodes":[{"author":{"login":LOGIN,"__typename":"User"},
                        "createdAt":date, "body":"has applied to work on this issue"}],
                        "pageInfo":{"hasPreviousPage":false}}
        });
        wave_core::github::activity::cache_activity(
            &fixture.store(),
            repo,
            number,
            &history,
            Utc::now(),
        )
        .unwrap();
    }
    // Wave 2 runs through December: the November application is out.
    let wave = envelope(
        &fixture.run(&["--offline", "--json", "applied", "--wave", "2"]),
        0,
    );
    assert_eq!(wave["data"].as_array().unwrap().len(), 2);
    assert_eq!(
        wave["meta"]["applications"]["window"]["since"],
        "2026-12-01T00:00:00Z"
    );
    let since = envelope(
        &fixture.run(&["--offline", "--json", "applied", "--since", "2026-12-04"]),
        0,
    );
    assert_eq!(since["data"].as_array().unwrap().len(), 1);
    assert_eq!(since["data"][0]["number"], 2);

    let human = fixture.run(&["--offline", "applied", "--wave", "2"]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("STATUS"), "{stdout}");
    assert!(stdout.contains("org/project#2"), "{stdout}");
    assert!(
        stdout.contains("2 applications by fixture-user from 2026-12-01T00:00:00Z"),
        "{stdout}"
    );
    assert!(stdout.contains("1 pending"), "{stdout}");
    assert!(stdout.contains("1/4"), "{stdout}");

    // Usage errors exit 2.
    assert_eq!(
        fixture
            .run(&["--offline", "applied", "--wave", "9"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        fixture
            .run(&["--offline", "applied", "--since", "soon"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        fixture
            .run(&["--offline", "applied", "--user", "bad user"])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn applied_separates_earned_points_from_open_work_and_pending_applications() {
    let fixture = seeded("applied-points");
    let now = Utc::now();
    let mut store = fixture.store();
    let mut apps = Vec::new();
    // GitHub still lists us on #5, but Wave awarded it to someone else.
    for (number, state, assignees, applicant, earned) in [
        (1, "open", vec![], Value::Null, Value::Null),
        (2, "open", vec![LOGIN], Value::Null, Value::Null),
        (
            3,
            "closed",
            vec![],
            json!({"user": {"gitHubUsername": "Fixture-User"}}),
            json!(121.5),
        ),
        (4, "closed", vec![LOGIN], Value::Null, json!(0)),
        (5, "closed", vec![LOGIN], json!("someone-else"), json!(999)),
        (6, "closed", vec!["another"], json!("another"), json!(600)),
        (7, "closed", vec![LOGIN], json!(LOGIN), Value::Null),
        (8, "open", vec![LOGIN], json!(LOGIN), Value::Null),
    ] {
        let mut issue = wave_row(number);
        issue["state"] = json!(state);
        issue["assignedApplicant"] = applicant;
        issue["pointsMultiplier"] = if number == 2 { json!(1.25) } else { json!(4) };
        issue["pointsEarned"] = earned;
        if number == 8 {
            issue["completedAt"] = json!("2026-12-09T00:00:00Z");
        }
        store.upsert_issue(&issue, now).unwrap();
        apps.push(application("org/project", number, state, &assignees));
        cache_comment_check(&store, LOGIN, "org/project", number, Some(now), now).unwrap();
    }
    cache_applications(&store, LOGIN, &apps, now).unwrap();
    drop(store);

    let out = envelope(&fixture.run(&["--offline", "--json", "applied"]), 0);
    let rows = out["data"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    assert_eq!(rows[0]["points"], 100);
    assert_eq!(rows[0]["points_multiplier"], 4);
    assert_eq!(rows[0]["weighted_points"], 400);
    assert_eq!(rows[0]["points_bucket"], "pending");
    assert_eq!(rows[1]["points_bucket"], "assigned");
    assert_eq!(rows[2]["points_bucket"], "earned");
    assert_eq!(rows[0].get("points_earned"), Some(&Value::Null));
    assert_eq!(rows[2]["weighted_points"], 1200);
    assert_eq!(rows[2]["points_earned"], 121.5);
    assert_eq!(rows[3]["points_earned"], 0);
    assert_eq!(rows[4]["status"], "assigned");
    assert_eq!(rows[5]["status"], "closed");
    for row in &rows[4..] {
        assert_eq!(row["points_earned"], Value::Null);
        assert_eq!(row["points_bucket"], Value::Null);
    }
    let summary = &out["meta"]["applications"];
    assert_eq!(summary["assigned"], 6);
    assert_eq!(
        summary["points"],
        json!({
            "earned": 121.5,
            "assigned": {"points": 200, "weighted_points": 250},
            "pending": {"points": 100, "weighted_points": 400}
        })
    );
    assert_eq!(summary["orgs"][0]["points"], summary["points"]);

    let stream = fixture.run(&["--offline", "--ndjson", "applied"]);
    assert!(stream.status.success());
    let lines: Vec<Value> = String::from_utf8(stream.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), rows.len());
    for (line, row) in lines.iter().zip(rows) {
        assert_eq!(line["data"][0], *row);
        assert_eq!(line["meta"]["applications"], *summary);
        assert_eq!(line["meta"]["requests"], 0);
    }

    let human = fixture.run(&["--offline", "applied"]);
    assert!(human.status.success());
    let table = String::from_utf8(human.stdout)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(table.contains("POINTS MULT WEIGHTED EARNED"), "{table}");
    assert!(table.contains("100 4x 400 - Application 1"), "{table}");
    assert!(table.contains("300 4x 1200 121.5 Application 3"), "{table}");
    assert!(table.contains("400 4x 1600 0 Application 4"), "{table}");
    assert!(table.contains("500 4x 2000 - Application 5"), "{table}");
    assert!(
        table.contains("121.5 earned · 200/250 assigned · 100/400 pending"),
        "{table}"
    );
}

#[test]
fn applied_keeps_zero_awards_distinct_from_unknown_ownership() {
    let fixture = seeded("applied-zero");
    let now = Utc::now();
    let mut store = fixture.store();
    let mut apps = Vec::new();
    for (number, repo, assignees, applicant, mirror, earned) in [
        (1, "org/project", vec![], json!(LOGIN), json!([]), json!(0)),
        (
            2,
            "other/project",
            vec![LOGIN],
            json!({"id": "opaque"}),
            json!([]),
            json!(250),
        ),
        (
            3,
            "other/project",
            vec![LOGIN, "other"],
            Value::Null,
            json!([]),
            json!(100),
        ),
        (
            4,
            "other/project",
            vec![LOGIN],
            Value::Null,
            json!([{"login": "other"}]),
            json!(150),
        ),
    ] {
        let mut issue = wave_row(number);
        issue["repo"]["gitHubRepoFullName"] = json!(repo);
        issue["state"] = json!("closed");
        issue["points"] = Value::Null;
        issue["assignedApplicant"] = applicant;
        issue["assignees"] = mirror;
        issue["pointsEarned"] = earned;
        store.upsert_issue(&issue, now).unwrap();
        apps.push(application(repo, number, "closed", &assignees));
        cache_comment_check(&store, LOGIN, repo, number, Some(now), now).unwrap();
    }
    cache_applications(&store, LOGIN, &apps, now).unwrap();
    drop(store);
    let out = envelope(&fixture.run(&["--offline", "--json", "applied"]), 0);
    let summary = &out["meta"]["applications"];
    assert_eq!(summary["wave_lookup"]["cached"], 4);
    assert_eq!(summary["points"]["earned"], 0);
    assert_eq!(summary["orgs"][0]["org"], "other");
    assert_eq!(summary["orgs"][0]["points"]["earned"], Value::Null);
    assert_eq!(summary["orgs"][1]["points"]["earned"], 0);
}

fn cache_current_wave(store: &mut Store, now: DateTime<Utc>) {
    let source = Source {
        active: Some(json!({
            "id": "wave-12", "waveNumber": 12, "status": "active",
            "startDate": now - TimeDelta::days(1), "endDate": now + TimeDelta::days(1),
        })),
    };
    Engine::new(store, &source, EngineConfig::default())
        .waves("stellar-id", Freshness::Fresh)
        .unwrap();
}

fn change_fixture(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    Engine::new(&mut store, &Source::default(), EngineConfig::default())
        .program("stellar", Freshness::Default)
        .unwrap();
    cache_current_wave(&mut store, Utc::now());
    fixture
}

fn search(fixture: &Fixture, login: &str, numbers: &[u64]) {
    search_with_owner(fixture, login, numbers, &[]);
}

fn search_with_owner(fixture: &Fixture, login: &str, numbers: &[u64], first_owner: &[&str]) {
    let now = Utc::now();
    let store = fixture.store();
    let mut rows = Vec::new();
    for &number in numbers {
        let owners = if number == 1 { first_owner } else { &[] };
        rows.push(application("org/project", number, "open", owners));
        cache_comment_check(&store, login, "org/project", number, Some(now), now).unwrap();
    }
    cache_applications(&store, login, &rows, now).unwrap();
}

fn observe(fixture: &Fixture, number: u64, owner: Value, excluded: Value) {
    let mut issue = wave_row(number);
    issue["assignedApplicant"] = owner;
    issue["excludedFromPendingApplicationLimit"] = excluded;
    fixture.store().upsert_issue(&issue, Utc::now()).unwrap();
}

fn changes(fixture: &Fixture, login: &str, wave: &str, code: i32) -> Value {
    envelope(
        &fixture.run(&[
            "--offline",
            "--json",
            "applied",
            "--user",
            login,
            "--wave",
            wave,
            "--changes",
        ]),
        code,
    )
}

#[test]
fn changes_track_assignments_and_slots_independently_and_only_once() {
    let fixture = change_fixture("application-changes");
    assert_eq!(
        fixture
            .run(&["--offline", "applied", "--changes"])
            .status
            .code(),
        Some(2)
    );
    search(&fixture, LOGIN, &[1]);
    observe(&fixture, 1, Value::Null, json!(false));
    let first = changes(&fixture, LOGIN, "current", 0);
    assert_eq!(first["data"], json!([]));
    assert_eq!(
        first["meta"]["applications"]["changes"],
        json!({"wave_number":12, "seeded":true, "complete":true})
    );
    assert_eq!(first["meta"]["applications"]["slots"]["remaining"], 14);

    observe(&fixture, 1, json!(LOGIN), json!(false));
    search_with_owner(&fixture, LOGIN, &[1], &[LOGIN]);
    // An ordinary listing must never consume a change.
    envelope(
        &fixture.run(&[
            "--offline",
            "--json",
            "applied",
            "--wave",
            "current",
            "--user",
            LOGIN,
        ]),
        0,
    );
    let mine = changes(&fixture, &LOGIN.to_ascii_uppercase(), "12", 10);
    assert_eq!(
        mine["data"],
        json!([{
            "type":"assigned_to_you", "from":"unassigned", "to":"mine", "slot_reason":"assigned",
            "repo":"org/project", "number":1, "url":"https://github.com/org/project/issues/1"
        }])
    );
    assert_eq!(changes(&fixture, LOGIN, "current", 0)["data"], json!([]));

    observe(&fixture, 1, json!("someone"), json!(false));
    search_with_owner(&fixture, LOGIN, &[1], &["someone"]);
    let out = fixture.run(&[
        "--offline",
        "--ndjson",
        "applied",
        "--wave",
        "12",
        "--user",
        LOGIN,
        "--changes",
    ]);
    assert_eq!(out.status.code(), Some(10));
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            assert_eq!(row["meta"]["requests"], 0);
            assert_eq!(row["data"].as_array().unwrap().len(), 1);
            row["data"][0].clone()
        })
        .collect();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["type"], "assigned_elsewhere");
    assert_eq!(events[1]["type"], "slot_released");
    assert_eq!(
        events[2],
        json!({"type":"remaining_changed","from":14,"to":15})
    );
    assert_eq!(changes(&fixture, LOGIN, "12", 0)["data"], json!([]));
    observe(&fixture, 1, Value::Null, json!(false));
    search(&fixture, LOGIN, &[1]);
    let again = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(again["data"][0]["type"], "unassigned");
    assert_eq!(again["data"][1]["type"], "slot_occupied");
    assert_eq!(again["data"][2]["to"], 14);
    assert!(fixture.store().watchlist().unwrap().is_empty());
}

#[test]
fn change_baselines_survive_missing_and_ambiguous_evidence() {
    let fixture = change_fixture("application-changes-partial");
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 1, Value::Null, json!(false));
    let early = changes(&fixture, LOGIN, "current", 1);
    assert_eq!(early["meta"]["applications"]["changes"]["seeded"], false);
    observe(&fixture, 2, Value::Null, json!(false));
    assert_eq!(
        changes(&fixture, LOGIN, "12", 0)["meta"]["applications"]["changes"]["seeded"],
        true
    );

    search(&fixture, LOGIN, &[1]);
    let missing = changes(&fixture, LOGIN, "12", 1);
    assert_eq!(missing["data"], json!([]));
    assert!(missing["meta"]["warnings"].to_string().contains("--db"));
    assert!(missing["meta"]["applications"]["slots"]["remaining"].is_null());
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 2, json!({"id":"opaque"}), json!(true));
    assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));
    let mut conflict = wave_row(2);
    conflict["assignedApplicant"] = json!(LOGIN);
    conflict["assignees"] = json!(["someone"]);
    conflict["state"] = json!("closed");
    fixture.store().upsert_issue(&conflict, Utc::now()).unwrap();
    observe(&fixture, 1, json!(LOGIN), Value::Null);
    search_with_owner(&fixture, LOGIN, &[1, 2], &[LOGIN]);
    let partial = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(partial["meta"]["partial"], true);
    assert_eq!(partial["data"].as_array().unwrap().len(), 1);
    assert_eq!(partial["data"][0]["type"], "assigned_to_you");
    assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));

    observe(&fixture, 1, json!(LOGIN), json!(true));
    observe(&fixture, 2, Value::Null, json!(false));
    let recovered = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(recovered["data"].as_array().unwrap().len(), 2);
    assert_eq!(recovered["data"][0]["type"], "slot_released");
    assert_eq!(
        recovered["data"][1],
        json!({"type":"remaining_changed","from":13,"to":14})
    );
    assert_eq!(changes(&fixture, LOGIN, "12", 0)["data"], json!([]));
}

#[test]
fn one_sided_assignment_or_closure_cannot_establish_a_release() {
    let fixture = change_fixture("application-changes-disagreement");
    search(&fixture, LOGIN, &[1]);
    observe(&fixture, 1, Value::Null, json!(false));
    changes(&fixture, LOGIN, "12", 0);
    let unchanged = || {
        let out = changes(&fixture, LOGIN, "12", 1);
        assert_eq!(out["data"], json!([]));
        assert!(out["meta"]["applications"]["slots"]["remaining"].is_null());
    };
    observe(&fixture, 1, json!("someone"), json!(false));
    unchanged();
    search_with_owner(&fixture, LOGIN, &[1], &["different"]);
    unchanged();
    observe(&fixture, 1, Value::Null, json!(false));
    unchanged();
    let closed = application("org/project", 1, "closed", &[]);
    cache_applications(&fixture.store(), LOGIN, &[closed], Utc::now()).unwrap();
    unchanged();
    let mut issue = wave_row(1);
    issue["state"] = json!("closed");
    fixture.store().upsert_issue(&issue, Utc::now()).unwrap();
    search(&fixture, LOGIN, &[1]);
    unchanged();
    search_with_owner(&fixture, LOGIN, &[1], &["someone"]);
    observe(&fixture, 1, json!("someone"), json!(false));
    let out = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(out["data"][0]["type"], "assigned_elsewhere");
    assert_eq!(out["data"][1]["type"], "slot_released");
    assert_eq!(out["data"][2]["type"], "remaining_changed");
    assert_eq!(changes(&fixture, LOGIN, "12", 0)["data"], json!([]));
}

#[test]
fn first_reliable_occupancy_after_a_gap_is_not_a_confirmed_transition() {
    let fixture = change_fixture("application-changes-first-occupied");
    search(&fixture, LOGIN, &[]);
    changes(&fixture, LOGIN, "12", 0);
    search(&fixture, LOGIN, &[1]);
    observe(&fixture, 1, Value::Null, Value::Null);
    assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));
    observe(&fixture, 1, Value::Null, json!(false));
    let out = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(out["data"][0]["type"], "first_observed_occupied");
    assert_eq!(out["data"][0]["from"], Value::Null);
    assert_eq!(out["data"][1]["type"], "remaining_changed");
    assert_eq!(changes(&fixture, LOGIN, "12", 0)["data"], json!([]));
}

#[test]
fn unassignment_requires_an_explicitly_empty_wave_mirror() {
    let fixture = change_fixture("application-changes-unassigned");
    search_with_owner(&fixture, LOGIN, &[1], &[LOGIN]);
    observe(&fixture, 1, json!(LOGIN), json!(false));
    changes(&fixture, LOGIN, "12", 0);
    search(&fixture, LOGIN, &[1]);
    let mut issue = wave_row(1);
    issue["assignees"] = Value::Null;
    issue["excludedFromPendingApplicationLimit"] = json!(true);
    fixture.store().upsert_issue(&issue, Utc::now()).unwrap();
    assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));
    observe(&fixture, 1, Value::Null, json!(false));
    let events = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(events["data"].as_array().unwrap().len(), 1);
    assert_eq!(events["data"][0]["type"], "unassigned");
    assert_eq!(events["data"][0]["from"], "mine");
}

fn github_changes(fixture: &Fixture, code: i32) -> Value {
    envelope(
        &fixture.run(&[
            "--offline",
            "--json",
            "applied",
            "--wave",
            "12",
            "--user",
            LOGIN,
            "--changes",
            "--github",
        ]),
        code,
    )
}

fn save_pr(fixture: &Fixture, n: u64, state: &str, truncated: bool, owners: Vec<String>) {
    use wave_core::github::{cache_status, GhIssueStatus, GhPr};
    let pr = GhPr::new(
        format!("https://github.com/org/project/pull/1{n}"),
        state,
        false,
        Some(true),
    );
    let mut status = GhIssueStatus::new("org/project", "open", owners, [pr]);
    status.truncated = truncated;
    cache_status(
        &fixture.store(),
        "org/project",
        n,
        Some(&status),
        Utc::now(),
    )
    .unwrap();
}

#[test]
fn partial_baseline_tracks_reliable_rows_and_prs_while_assignees_conflict() {
    let fixture = change_fixture("partial-baseline");
    let run = |code| github_changes(&fixture, code);
    let conflicting_status = |state| save_pr(&fixture, 2, state, false, vec!["someone".into()]);
    let pending = json!([{
        "repo": "org/project", "number": 2, "reason": "github_assignees_conflict"
    }]);
    search(&fixture, LOGIN, &[1, 2]);
    for n in [1, 2] {
        observe(&fixture, n, Value::Null, json!(false));
    }
    save_pr(&fixture, 1, "open", false, vec![]);
    conflicting_status("open");
    let first = run(1);
    let check = &first["meta"]["applications"]["changes"];
    assert_eq!(check["seeded"], true);
    assert_eq!(check["complete"], false);
    assert_eq!(check["pending"], pending);
    assert_eq!(check["github"]["seeded"], true);
    assert_eq!(first["meta"]["partial"], true);
    assert!(first["meta"]["applications"]["slots"]["remaining"].is_null());
    assert_eq!(first["data"], json!([]));
    let warnings = first["meta"]["warnings"].to_string().to_ascii_lowercase();
    for source in ["org/project#2", "github", "status", "search", "assignee"] {
        assert!(warnings.contains(source), "{warnings}");
    }
    let repeat = run(1);
    assert_eq!(repeat["meta"]["applications"]["changes"]["seeded"], false);
    assert_eq!(
        repeat["meta"]["applications"]["changes"]["pending"],
        pending
    );
    assert_eq!(repeat["data"], json!([]));

    // The PR is independently observable, even on the disputed issue.
    conflicting_status("closed");
    let pr = run(10);
    assert_eq!(pr["data"].as_array().unwrap().len(), 1);
    assert_eq!(pr["data"][0]["number"], 2);
    assert_eq!(pr["data"][0]["type"], "pr_state_changed");
    assert_eq!(pr["data"][0]["from"], "open");
    assert_eq!(pr["data"][0]["to"], "closed");

    search_with_owner(&fixture, LOGIN, &[1, 2], &[LOGIN]);
    observe(&fixture, 1, json!(LOGIN), json!(false));
    save_pr(&fixture, 1, "open", false, vec![LOGIN.into()]);
    conflicting_status("closed");
    let assigned = run(10);
    assert_eq!(assigned["meta"]["partial"], true);
    assert_eq!(
        assigned["meta"]["applications"]["changes"]["pending"],
        pending
    );
    assert_eq!(assigned["data"].as_array().unwrap().len(), 1);
    assert_eq!(assigned["data"][0]["number"], 1);
    assert_eq!(assigned["data"][0]["type"], "assigned_to_you");
    assert_eq!(assigned["data"][0]["from"], "unassigned");
    assert_eq!(run(1)["data"], json!([]));

    // #2 was in the initial search. Only the genuinely new #3 is an event.
    search_with_owner(&fixture, LOGIN, &[1, 2, 3], &[LOGIN]);
    observe(&fixture, 3, Value::Null, json!(false));
    save_pr(&fixture, 2, "closed", false, vec![]);
    save_pr(&fixture, 3, "open", false, vec![]);
    let recovered = run(10);
    assert_eq!(recovered["meta"]["partial"], false);
    assert_eq!(
        recovered["meta"]["applications"]["changes"]["complete"],
        true
    );
    assert_eq!(recovered["data"].as_array().unwrap().len(), 1);
    assert_eq!(recovered["data"][0]["number"], 3);
    assert_eq!(recovered["data"][0]["type"], "first_observed_occupied");
    assert_eq!(run(0)["data"], json!([]));
}

#[test]
fn partial_baseline_requires_a_reliable_row_and_retains_prior_ownership() {
    let fixture = change_fixture("partial-baseline-wave");
    let run = |code| changes(&fixture, LOGIN, "current", code);
    let pending = json!([{
        "repo": "org/project", "number": 1, "reason": "wave_assignees_conflict"
    }]);
    search(&fixture, LOGIN, &[1]);
    observe(&fixture, 1, json!(LOGIN), json!(false));
    let none = run(1);
    let check = &none["meta"]["applications"]["changes"];
    assert_eq!(check["seeded"], false);
    assert_eq!(check["complete"], false);
    assert_eq!(check["pending"], pending);
    assert_eq!(none["data"], json!([]));

    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 2, Value::Null, json!(false));
    let first = run(1);
    let check = &first["meta"]["applications"]["changes"];
    assert_eq!(check["seeded"], true);
    assert_eq!(check["complete"], false);
    assert_eq!(check["pending"], pending);
    assert_eq!(first["meta"]["partial"], true);
    assert_eq!(first["data"], json!([]));
    let warnings = first["meta"]["warnings"].to_string().to_ascii_lowercase();
    for source in ["org/project#1", "github", "wave", "assignee"] {
        assert!(warnings.contains(source), "{warnings}");
    }

    // The initial conflict resolves to an assignment, without a known transition.
    search_with_owner(&fixture, LOGIN, &[1, 2], &[LOGIN]);
    let settled = run(0);
    assert_eq!(settled["data"], json!([]));
    assert_eq!(settled["meta"]["applications"]["changes"]["complete"], true);
    assert_eq!(settled["meta"]["partial"], false);

    // A later conflict must not erase the observed assignment.
    search(&fixture, LOGIN, &[1, 2]);
    assert_eq!(run(1)["data"], json!([]));
    observe(&fixture, 1, Value::Null, json!(false));
    let recovered = run(10);
    assert_eq!(recovered["data"].as_array().unwrap().len(), 1);
    assert_eq!(recovered["data"][0]["number"], 1);
    assert_eq!(recovered["data"][0]["type"], "unassigned");
    assert_eq!(recovered["data"][0]["from"], "mine");
    assert_eq!(run(0)["data"], json!([]));
}

#[test]
fn partial_baseline_keeps_a_missing_issue_until_owner_and_slot_recover() {
    let fixture = change_fixture("partial-baseline-gap");
    let run = |code| changes(&fixture, LOGIN, "12", code);
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 1, json!(LOGIN), json!(false));
    observe(&fixture, 2, Value::Null, json!(false));
    assert_eq!(run(1)["meta"]["applications"]["changes"]["seeded"], true);

    search(&fixture, LOGIN, &[2]);
    let gap = run(1);
    assert!(gap["meta"]["applications"]["slots"]["remaining"].is_null());
    assert_eq!(gap["data"], json!([]));

    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 1, Value::Null, Value::Null);
    let owner_only = run(1);
    assert_eq!(owner_only["data"], json!([]));
    assert_eq!(
        owner_only["meta"]["applications"]["changes"]["pending"][0]["reason"],
        "slot_unknown"
    );
    observe(&fixture, 1, Value::Null, json!(false));
    let full = run(0);
    assert_eq!(full["data"], json!([]));
    assert_eq!(full["meta"]["applications"]["slots"]["remaining"], 13);
}

#[test]
fn an_unavailable_status_cannot_resolve_an_initial_github_conflict() {
    let fixture = change_fixture("partial-baseline-status");
    search(&fixture, LOGIN, &[1, 2]);
    for n in [1, 2] {
        observe(&fixture, n, Value::Null, json!(false));
    }
    save_pr(&fixture, 1, "open", false, vec!["other".into()]);
    save_pr(&fixture, 2, "open", false, vec![]);
    let first = github_changes(&fixture, 1);
    assert_eq!(first["meta"]["applications"]["changes"]["seeded"], true);
    wave_core::github::cache_status(&fixture.store(), "org/project", 1, None, Utc::now()).unwrap();
    let missing = changes(&fixture, LOGIN, "12", 1);
    assert_eq!(
        missing["meta"]["applications"]["changes"]["pending"][0]["number"],
        1
    );
    assert!(missing["meta"]["applications"]["slots"]["remaining"].is_null());

    search_with_owner(&fixture, LOGIN, &[1, 2], &["other"]);
    observe(&fixture, 1, json!("other"), json!(false));
    save_pr(&fixture, 1, "open", false, vec!["other".into()]);
    assert_eq!(github_changes(&fixture, 0)["data"], json!([]));
}

#[test]
fn partial_baseline_remembers_conflicts_before_and_after_initialization() {
    let fixture = change_fixture("partial-baseline-only-conflict");
    search(&fixture, LOGIN, &[1]);
    observe(&fixture, 1, Value::Null, json!(false));
    save_pr(&fixture, 1, "open", false, vec!["other".into()]);
    let first = github_changes(&fixture, 1);
    assert_eq!(first["meta"]["applications"]["changes"]["seeded"], false);
    wave_core::github::cache_status(&fixture.store(), "org/project", 1, None, Utc::now()).unwrap();
    let unconfirmed = changes(&fixture, LOGIN, "12", 1);
    assert_eq!(
        unconfirmed["meta"]["applications"]["changes"]["seeded"],
        false
    );
    save_pr(&fixture, 1, "open", false, vec![]);
    assert_eq!(
        github_changes(&fixture, 0)["meta"]["applications"]["changes"]["seeded"],
        true
    );

    // A new application is in scope even while its ownership is disputed.
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 2, json!("other"), json!(false));
    assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));
    search(&fixture, LOGIN, &[1]);
    let gap = changes(&fixture, LOGIN, "12", 1);
    assert!(gap["meta"]["applications"]["slots"]["remaining"].is_null());
    assert_eq!(
        gap["meta"]["applications"]["changes"]["pending"][0]["number"],
        2
    );
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 2, Value::Null, json!(false));
    let confirmed = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(confirmed["data"][0]["type"], "first_observed_occupied");
    assert_eq!(confirmed["data"][0]["number"], 2);
    assert_eq!(changes(&fixture, LOGIN, "12", 0)["data"], json!([]));
}

#[test]
fn an_incomplete_first_check_remembers_a_github_conflict() {
    let fixture = change_fixture("partial-baseline-scope");
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 1, Value::Null, json!(false));
    save_pr(&fixture, 1, "open", false, vec!["other".into()]);
    // The Wave record of #2 is missing, so nothing can be confirmed yet.
    let first = github_changes(&fixture, 1);
    let check = &first["meta"]["applications"]["changes"];
    assert_eq!(check["seeded"], false);
    assert_eq!(check["pending"][0]["reason"], "github_assignees_conflict");
    assert_eq!(first["data"], json!([]));

    // The scope completes, but the status that disagreed is unavailable.
    observe(&fixture, 2, Value::Null, json!(false));
    wave_core::github::cache_status(&fixture.store(), "org/project", 1, None, Utc::now()).unwrap();
    let second = changes(&fixture, LOGIN, "12", 1);
    let check = &second["meta"]["applications"]["changes"];
    assert_eq!(check["seeded"], true);
    assert_eq!(
        check["pending"],
        json!([{"repo": "org/project", "number": 1, "reason": "github_status_unconfirmed"}])
    );
    assert_eq!(second["data"], json!([]));

    // Search catches up with an assignment the first check already saw.
    search_with_owner(&fixture, LOGIN, &[1, 2], &["other"]);
    observe(&fixture, 1, json!("other"), json!(false));
    save_pr(&fixture, 1, "open", false, vec!["other".into()]);
    save_pr(&fixture, 2, "open", false, vec![]);
    assert_eq!(github_changes(&fixture, 0)["data"], json!([]));

    // Another incomplete check leaves the reliable baseline in place.
    search_with_owner(&fixture, LOGIN, &[1, 2, 3], &["other"]);
    assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));
    search(&fixture, LOGIN, &[1, 2]);
    observe(&fixture, 1, Value::Null, json!(false));
    save_pr(&fixture, 1, "open", false, vec![]);
    let released = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(released["data"][0]["type"], "unassigned");
    assert_eq!(released["data"][0]["from"], "other");
}

#[test]
fn partial_pr_checks_seed_and_recover_each_issue_independently() {
    let fixture = change_fixture("application-pr-recovery");
    search(&fixture, LOGIN, &[1, 2]);
    for n in [1, 2] {
        observe(&fixture, n, Value::Null, json!(false));
    }
    let run = |code| github_changes(&fixture, code);
    let save = |n, state, truncated, owners| save_pr(&fixture, n, state, truncated, owners);
    save(1, "open", false, vec![]);
    save(2, "open", true, vec![]);
    assert_eq!(
        run(1)["meta"]["applications"]["changes"]["github"]["seeded"],
        true
    );
    save(1, "closed", false, vec![]);
    let partial = run(10);
    assert_eq!(partial["meta"]["partial"], true);
    assert_eq!(partial["data"][0]["number"], 1);
    assert_eq!(partial["data"][0]["type"], "pr_state_changed");
    save(2, "closed", false, vec![]);
    assert_eq!(run(0)["data"], json!([]));
    save(2, "open", false, vec![]);
    assert_eq!(run(10)["data"][0]["number"], 2);
    assert_eq!(run(0)["data"], json!([]));

    // A newer status contradicts both search and Wave: no release yet.
    search_with_owner(&fixture, LOGIN, &[1, 2], &["someone"]);
    observe(&fixture, 1, json!("someone"), json!(false));
    save(1, "closed", false, vec![]);
    assert_eq!(run(1)["data"], json!([]));
    // Turning off PR events does not resolve the ownership conflict.
    let plain = changes(&fixture, LOGIN, "12", 1);
    assert_eq!(plain["data"], json!([]));
    assert!(plain["meta"]["applications"]["slots"]["remaining"].is_null());
    assert!(plain["meta"]["applications"]["changes"]
        .get("github")
        .is_none());
    save(1, "closed", false, vec!["someone".into()]);
    assert_eq!(run(10)["data"][1]["type"], "slot_released");
    assert_eq!(run(0)["data"], json!([]));
}

#[test]
fn github_link_and_state_changes_are_opt_in_and_preserve_unknowns() {
    use wave_core::github::{cache_status, GhIssueStatus, GhPr};
    let fixture = change_fixture("application-changes-prs");
    search_with_owner(&fixture, LOGIN, &[1], &[LOGIN]);
    observe(&fixture, 1, json!(LOGIN), json!(false));
    let run = |code| {
        envelope(
            &fixture.run(&[
                "--offline",
                "--json",
                "applied",
                "--wave",
                "current",
                "--user",
                LOGIN,
                "--changes",
                "--github",
            ]),
            code,
        )
    };
    let plain = changes(&fixture, LOGIN, "12", 0);
    assert!(plain["meta"]["applications"]["changes"]
        .get("github")
        .is_none());
    let missing = run(1);
    assert_eq!(
        missing["meta"]["applications"]["changes"]["github"]["unknown"],
        1
    );
    let url = "https://github.com/org/project/pull/12";
    let second = "https://github.com/elsewhere/other/pull/87";
    let save = |prs: Vec<GhPr>, truncated, at| {
        let mut status = GhIssueStatus::new("org/project", "open", [LOGIN.into()], prs);
        status.truncated = truncated;
        cache_status(&fixture.store(), "org/project", 1, Some(&status), at).unwrap();
    };
    let open = GhPr::new(url, "open", false, Some(false));
    save(vec![open.clone()], false, Utc::now() - TimeDelta::hours(2));
    assert_eq!(
        run(1)["meta"]["applications"]["changes"]["github"]["seeded"],
        false
    );
    save(vec![open.clone()], false, Utc::now());
    let seeded = run(0);
    assert_eq!(
        seeded["meta"]["applications"]["changes"]["github"],
        json!({
            "checked":1, "seeded":true, "complete":true, "unknown":0, "truncated":0
        })
    );
    assert_eq!(seeded["data"], json!([]));

    let mention = GhPr::new(second, "merged", false, Some(false));
    save(vec![open, mention.clone()], false, Utc::now());
    assert_eq!(changes(&fixture, LOGIN, "12", 0)["data"], json!([]));
    let linked = run(10);
    assert_eq!(
        linked["data"],
        json!([{
            "type":"pr_linked", "url":second, "repo":"org/project", "number":1,
            "state":"merged", "relation":"mention", "from":null, "to":"mention",
        }])
    );
    assert_eq!(run(0)["data"], json!([]));
    let merged = GhPr::new(url, "merged", false, Some(true));
    save(vec![merged.clone()], true, Utc::now());
    let truncated = run(1);
    assert_eq!(
        truncated["meta"]["applications"]["changes"]["github"]["truncated"],
        1
    );
    assert_eq!(truncated["data"], json!([]));
    save(
        vec![GhPr::new(url, "unknown", false, None)],
        false,
        Utc::now(),
    );
    let unknown = run(1);
    assert_eq!(
        unknown["meta"]["applications"]["changes"]["github"]["unknown"],
        1
    );
    assert_eq!(unknown["data"], json!([]));
    save(vec![merged, mention], false, Utc::now());
    let confirmed = run(10);
    assert_eq!(confirmed["data"].as_array().unwrap().len(), 2);
    assert_eq!(confirmed["data"][0]["type"], "pr_relation_changed");
    assert_eq!(confirmed["data"][0]["from"], "mention");
    assert_eq!(confirmed["data"][0]["to"], "closing");
    assert_eq!(confirmed["data"][1]["type"], "pr_state_changed");
    assert_eq!(confirmed["data"][1]["from"], "open");
    assert_eq!(confirmed["data"][1]["to"], "merged");
    assert_eq!(confirmed["data"][1]["url"], url);
    assert_eq!(run(0)["data"], json!([]));
}

#[test]
fn changes_require_recent_program_schedule_and_absence_evidence() {
    let fixture = change_fixture("application-changes-expired-metadata");
    let config = fixture.root.join("config.toml");
    search(&fixture, LOGIN, &[1, 6]);
    observe(&fixture, 1, Value::Null, json!(false));
    let missing = Engine::new(
        &mut fixture.store(),
        &Source::default(),
        EngineConfig::default(),
    )
    .issues_by_github("stellar", &[("org/project".into(), 6)], Freshness::Default)
    .unwrap();
    assert_eq!(missing.results[0].0, WaveLookup::NotInWave);
    for key in ["program_ttl", "waves_ttl", "listing_ttl"] {
        fs::write(&config, format!("{key} = '0s'")).unwrap();
        let expired = changes(&fixture, LOGIN, "current", 1);
        assert_eq!(expired["meta"]["applications"]["changes"]["seeded"], false);
        assert!(expired["meta"]["applications"]["slots"]["remaining"].is_null());
    }
    fs::write(&config, "").unwrap();
    let seed = changes(&fixture, LOGIN, "current", 0);
    assert_eq!(seed["meta"]["applications"]["changes"]["seeded"], true);
    observe(&fixture, 1, json!(LOGIN), json!(true));
    search_with_owner(&fixture, LOGIN, &[1, 6], &[LOGIN]);
    for key in ["program_ttl", "waves_ttl"] {
        fs::write(&config, format!("{key} = '0s'")).unwrap();
        assert_eq!(changes(&fixture, LOGIN, "12", 1)["data"], json!([]));
    }
    fs::write(&config, "").unwrap();
    let reliable = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(reliable["data"][0]["type"], "assigned_to_you");
    assert_eq!(reliable["data"][1]["type"], "slot_released");
    assert_eq!(reliable["data"][2]["type"], "remaining_changed");
}

#[test]
fn an_observed_issue_that_left_wave_is_a_gap_distinct_from_a_missing_search_hit() {
    let fixture = change_fixture("application-changes-left-wave");
    search(&fixture, LOGIN, &[1, 6]);
    observe(&fixture, 1, Value::Null, json!(false));
    observe(&fixture, 6, Value::Null, json!(false));
    changes(&fixture, LOGIN, "12", 0);
    let absent = Engine::new(
        &mut fixture.store(),
        &Source::default(),
        EngineConfig::default(),
    )
    .issues_by_github("stellar", &[("org/project".into(), 6)], Freshness::Fresh)
    .unwrap();
    assert_eq!(absent.results[0].0, WaveLookup::NotInWave);
    let report = changes(&fixture, LOGIN, "12", 1);
    assert_eq!(report["data"], json!([]));
    assert_eq!(
        report["meta"]["applications"]["changes"]["gaps"],
        json!([{"repo":"org/project", "number":6, "reason":"not_in_wave"}])
    );
}

#[test]
fn change_lookups_refresh_only_expired_records_and_respect_the_budget() {
    let mut store = Store::memory().unwrap();
    let now = Utc::now();
    store
        .upsert_issue(&wave_row(1), now - TimeDelta::hours(1))
        .unwrap();
    store.upsert_issue(&wave_row(2), now).unwrap();
    let refs = [("org/project".to_owned(), 1), ("org/project".to_owned(), 2)];
    let source = Source::default();
    let mut engine = Engine::new(
        &mut store,
        &source,
        EngineConfig {
            max_requests: 0,
            ..EngineConfig::default()
        },
    );
    let results = engine
        .issues_by_github_recent("stellar", "stellar-id", &refs, Freshness::Default)
        .unwrap()
        .results;
    assert_eq!(results[0].fallback, Some(WaveLookup::SkippedBudget));
    assert_eq!(results[1].fallback, None);
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    let results = engine
        .issues_by_github_recent("stellar", "stellar-id", &refs, Freshness::Default)
        .unwrap()
        .results;
    assert_eq!(results[0].how, WaveLookup::Fetched);
    assert_eq!(results[1].how, WaveLookup::Cached);
}

#[test]
fn changes_after_an_empty_seed_are_specific_to_the_program() {
    let fixture = change_fixture("application-changes-program");
    search(&fixture, LOGIN, &[]);
    let empty = changes(&fixture, LOGIN, "current", 0);
    assert_eq!(empty["meta"]["applications"]["changes"]["seeded"], true);
    search_with_owner(&fixture, LOGIN, &[1], &[LOGIN]);
    observe(&fixture, 1, json!(LOGIN), json!(false));

    let now = Utc::now();
    let mut store = fixture.store();
    let source = Source {
        active: Some(json!({
            "waveNumber":12,"status":"active","startDate":now - TimeDelta::days(1),
            "endDate":now + TimeDelta::days(1)
        })),
    };
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    engine.program("example", Freshness::Default).unwrap();
    engine.waves("example-id", Freshness::Default).unwrap();
    let mut issue = wave_row(1);
    issue["id"] = json!("other-program-issue");
    issue["waveProgramId"] = json!("example-id");
    issue["assignedApplicant"] = json!(LOGIN);
    issue["excludedFromPendingApplicationLimit"] = json!(false);
    store.upsert_issue(&issue, now).unwrap();
    drop(store);
    let other = envelope(
        &fixture.run(&[
            "--program",
            "example",
            "--offline",
            "--json",
            "applied",
            "--wave",
            "12",
            "--changes",
            "--user",
            LOGIN,
        ]),
        0,
    );
    assert_eq!(other["meta"]["applications"]["changes"]["seeded"], true);
    let assigned = changes(&fixture, LOGIN, "current", 10);
    assert_eq!(assigned["data"][0]["type"], "assigned_to_you");
    assert!(assigned["data"][0]["from"].is_null());
    assert_eq!(
        assigned["data"][1],
        json!({"type":"remaining_changed","from":15,"to":14})
    );
}

#[test]
fn stale_read_cannot_seed_or_release_and_account_and_wave_are_independent() {
    let fixture = change_fixture("application-changes-stale");
    search(&fixture, LOGIN, &[1]);
    let mut issue = wave_row(1);
    issue["excludedFromPendingApplicationLimit"] = json!(false);
    let old = Utc::now() - TimeDelta::hours(1);
    fixture.store().upsert_issue(&issue, old).unwrap();
    let stale = changes(&fixture, LOGIN, "12", 1);
    assert_eq!(stale["meta"]["applications"]["changes"]["seeded"], false);
    observe(&fixture, 1, Value::Null, json!(false));
    changes(&fixture, LOGIN, "12", 0);
    // An expired search cannot be combined with a newer Wave release.
    observe(&fixture, 1, json!(LOGIN), json!(true));
    search_with_owner(&fixture, LOGIN, &[1], &[LOGIN]);
    let config = fixture.root.join("config.toml");
    fs::write(&config, "github_ttl = '0s'").unwrap();
    let fallback = changes(&fixture, LOGIN, "current", 1);
    assert_eq!(fallback["data"], json!([]));
    fs::write(&config, "").unwrap();
    search_with_owner(&fixture, "another", &[1], &[LOGIN]);
    let other = changes(&fixture, "another", "12", 0);
    assert_eq!(other["meta"]["applications"]["changes"]["seeded"], true);
    let mine = changes(&fixture, LOGIN, "12", 10);
    assert_eq!(mine["data"][0]["type"], "assigned_to_you");
    assert_eq!(mine["data"][1]["type"], "slot_released");

    let now = Utc::now();
    let source = Source {
        active: Some(json!({
            "waveNumber":13,"status":"active","startDate":now - TimeDelta::days(1),
            "endDate":now + TimeDelta::days(1)
        })),
    };
    Engine::new(&mut fixture.store(), &source, EngineConfig::default())
        .waves("stellar-id", Freshness::Fresh)
        .unwrap();
    let next = changes(&fixture, LOGIN, "current", 0);
    assert_eq!(next["meta"]["applications"]["changes"]["wave_number"], 13);
    assert_eq!(next["meta"]["applications"]["changes"]["seeded"], true);
}

#[test]
fn applied_wave_keeps_applications_but_excludes_rewards_resolved_elsewhere() {
    let fixture = seeded("applied-resolution-wave");
    let now = Utc::now();
    let mut store = fixture.store();
    cache_current_wave(&mut store, now);
    let mut apps = Vec::new();
    for (number, resolved, earned) in [
        (1, json!({"waveNumber": 11, "id": "wave-11"}), 725),
        (2, json!({"waveNumber": 13}), 100),
        (3, json!({"id": "wave-11"}), 200),
        (4, json!({"waveNumber": 12, "id": "wave-12"}), 300),
        (5, Value::Null, 50),
    ] {
        let mut issue = wave_row(number);
        issue["state"] = json!("closed");
        issue["assignedApplicant"] = json!(LOGIN);
        issue["pointsEarned"] = json!(earned);
        issue["resolvedInWave"] = resolved;
        store.upsert_issue(&issue, now).unwrap();
        apps.push(application("org/project", number, "closed", &[LOGIN]));
        cache_comment_check(&store, LOGIN, "org/project", number, Some(now), now).unwrap();
    }
    cache_applications(&store, LOGIN, &apps, now).unwrap();
    drop(store);
    for wave in ["12", "current"] {
        let out = envelope(
            &fixture.run(&["--offline", "--json", "applied", "--wave", wave]),
            0,
        );
        let summary = &out["meta"]["applications"];
        assert_eq!(out["data"].as_array().unwrap().len(), 5);
        assert_eq!(summary["assigned"], 5);
        assert_eq!(summary["points"]["earned"], 350);
        assert_eq!(summary["orgs"][0]["points"]["earned"], 350);
        assert_eq!(out["data"][0]["points_earned"], Value::Null);
        assert_eq!(out["data"][0]["points_bucket"], Value::Null);
    }
    for args in [
        vec!["--offline", "--json", "applied"],
        vec!["--offline", "--json", "applied", "--since", "7d"],
    ] {
        let out = envelope(&fixture.run(&args), 0);
        assert_eq!(out["meta"]["applications"]["points"]["earned"], 1375);
        assert_eq!(out["data"][0]["points_earned"], 725);
    }
}

#[test]
fn applied_counts_slots_separately_from_status_and_scopes_limit_warnings() {
    let fixture = seeded("applied-limits");
    let mut store = fixture.store();
    let now = Utc::now();
    cache_current_wave(&mut store, now);
    let mut apps = Vec::new();
    for number in 1..=28 {
        let (repo, state, assignees) = match number {
            1..=5 => ("waiting/r", "open", vec![]),
            6..=8 => ("one/r", "open", vec![LOGIN]),
            9..=11 => ("two/r", "open", vec![LOGIN]),
            12..=19 => ("other/r", "open", vec!["someone"]),
            20..=23 => ("full/r", "closed", vec![LOGIN]),
            _ => ("other/r", "closed", vec![]),
        };
        let mut issue = wave_row(number);
        issue["repo"]["gitHubRepoFullName"] = json!(repo);
        issue["state"] = json!(state);
        issue["assignedApplicant"] = json!(assignees.first());
        issue["excludedFromPendingApplicationLimit"] = json!(false);
        if (20..=23).contains(&number) {
            issue["pointsEarned"] = json!(150);
        }
        store.upsert_issue(&issue, now).unwrap();
        apps.push(application(repo, number, state, &assignees));
        cache_comment_check(&store, LOGIN, repo, number, Some(now), now).unwrap();
    }
    cache_applications(&store, LOGIN, &apps, now).unwrap();
    drop(store);
    let run = |scope, value| {
        envelope(
            &fixture.run(&["--offline", "--json", "applied", scope, value]),
            0,
        )
    };
    let out = run("--wave", "current");
    let summary = &out["meta"]["applications"];
    assert_eq!(summary["pending"], 13);
    assert_eq!(summary["assigned"], 10);
    assert_eq!(summary["closed"], 5);
    let slots = &summary["slots"];
    assert_eq!(slots["waiting"], 5);
    assert_eq!(slots["assigned"], 6);
    assert_eq!(slots["occupied"], 11);
    assert_eq!(slots["unknown"], 0);
    assert_eq!(slots["remaining"], 4);
    assert!(out["meta"]["warnings"].to_string().contains("full: 4"));
    let rows = out["data"].as_array().unwrap();
    for row in rows {
        let n = row["number"].as_u64().unwrap();
        assert_eq!(row["waiting"], n <= 5);
        assert_eq!(row["counts_toward_limit"], n <= 11);
        if (12..=19).contains(&n) {
            assert_eq!(row["slot_reason"], "assigned_elsewhere");
        }
        assert_eq!(row["wave_lookup"], "cached");
        assert_eq!(row["wave_refresh_fallback"], Value::Null);
        assert_eq!(
            row["wave_fetched_at"]
                .as_str()
                .map(time)
                .unwrap()
                .timestamp_millis(),
            now.timestamp_millis()
        );
    }
    let since = run("--since", "7d");
    assert_eq!(
        since["meta"]["applications"]["slots"]["remaining"],
        Value::Null
    );
    assert!(!since["meta"]["warnings"].to_string().contains("full:"));
    let human = fixture.run(&["--offline", "applied", "--wave", "12"]);
    let table = String::from_utf8(human.stdout).unwrap();
    assert!(
        table.contains("11/15") && table.contains("4 remaining"),
        "{table}"
    );
    assert!(
        table.contains("assigned_elsewhere") && table.contains("cached"),
        "{table}"
    );

    // The same search with one uncertain release can't establish remaining capacity.
    let mut issue = wave_row(6);
    issue["repo"]["gitHubRepoFullName"] = json!("one/r");
    issue["assignedApplicant"] = json!(LOGIN);
    fixture.store().upsert_issue(&issue, Utc::now()).unwrap();
    let uncertain = run("--wave", "12");
    let slots = &uncertain["meta"]["applications"]["slots"];
    assert_eq!(slots["unknown"], 1);
    assert_eq!(slots["remaining"], Value::Null);
}

#[test]
fn applied_distinguishes_other_programs_from_missing_wave_data() {
    let fixture = seeded("applied-other-program");
    let now = Utc::now();
    let mut store = fixture.store();
    cache_current_wave(&mut store, now);
    let mut issue = wave_row(1);
    issue["excludedFromPendingApplicationLimit"] = json!(false);
    store.upsert_issue(&issue, now).unwrap();
    let mut apps = vec![application("org/project", 1, "open", &[])];
    apps.extend((6..=9).map(|n| application("other/repo", n, "open", &[LOGIN])));
    cache_applications(&store, LOGIN, &apps, now).unwrap();
    for app in &apps {
        cache_comment_check(&store, LOGIN, &app.repo, app.number, Some(now), now).unwrap();
    }
    drop(store);
    let run = || {
        envelope(
            &fixture.run(&["--offline", "--json", "applied", "--wave", "current"]),
            0,
        )
    };
    let missing = run();
    assert_eq!(
        missing["meta"]["applications"]["orgs"][0]["wave_assigned"],
        0
    );
    assert_eq!(missing["meta"]["applications"]["slots"]["unknown"], 4);
    assert_eq!(
        missing["meta"]["applications"]["slots"]["remaining"],
        Value::Null
    );
    let mut store = fixture.store();
    let refs = (6..=9)
        .map(|n| ("other/repo".to_owned(), n))
        .collect::<Vec<_>>();
    Engine::new(&mut store, &Source::default(), EngineConfig::default())
        .issues_by_github("stellar", &refs, Freshness::Default)
        .unwrap();
    drop(store);
    let out = run();
    let summary = &out["meta"]["applications"];
    assert_eq!(summary["wave_lookup"]["not_in_wave"], 4);
    assert_eq!(summary["assigned"], 4);
    assert_eq!(summary["orgs"][0]["wave_assigned"], 0);
    assert_eq!(summary["slots"]["occupied"], 1);
    assert_eq!(summary["slots"]["remaining"], 14);
    assert!(!out["meta"]["warnings"].to_string().contains("other:"));
    let row = &out["data"][1];
    assert_eq!(row["status"], "assigned");
    assert_eq!(row["counts_toward_limit"], false);
    assert_eq!(row["slot_reason"], "not_in_wave");
}

#[test]
fn applied_search_predating_the_wave_cannot_estimate_free_slots() {
    let fixture = Fixture::new("applied-old-search");
    let now = Utc::now();
    let mut store = fixture.store();
    Engine::new(&mut store, &Source::default(), EngineConfig::default())
        .program("stellar", Freshness::Default)
        .unwrap();
    cache_current_wave(&mut store, now);
    cache_applications(&store, LOGIN, &[], now - TimeDelta::days(2)).unwrap();
    drop(store);
    let out = envelope(
        &fixture.run(&[
            "--offline",
            "--json",
            "applied",
            "--user",
            LOGIN,
            "--wave",
            "current",
        ]),
        0,
    );
    assert_eq!(
        out["meta"]["applications"]["slots"]["remaining"],
        Value::Null
    );
    assert_eq!(out["meta"]["partial"], true);
    assert!(out["meta"]["warnings"]
        .to_string()
        .contains("predates the selected wave"));
}

#[test]
fn applied_needs_a_login() {
    let fixture = Fixture::new("applied-no-login");
    let out = fixture.run(&["applied"]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--user LOGIN"), "{stderr}");
    // Offline with a --user but nothing cached: partial, with a hint.
    let out = fixture.run(&["--offline", "--json", "applied", "--user", LOGIN]);
    let out = envelope(&out, 0);
    assert_eq!(out["meta"]["partial"], true);
    assert!(out["meta"]["warnings"][0]
        .as_str()
        .unwrap()
        .contains("run `dwave applied` online first"));
}

#[test]
fn exclude_applied_leaves_out_applications_and_fills_the_page() {
    let fixture = seeded("exclude-applied");
    let list = |extra: &[&str]| {
        let mut args = vec!["--offline", "--json", "issues", "--preset", "unassigned"];
        args.extend(extra);
        envelope(&fixture.run(&args), 0)
    };
    let all = list(&[]);
    assert_eq!(all["data"].as_array().unwrap().len(), 5);
    assert!(all["meta"].get("applied_check").is_none());

    // #2 and #4 are applications; #5 only has the user's comment. The page
    // of two still fills from the rows behind it.
    let out = list(&["--exclude-applied", "--limit", "2"]);
    let numbers: Vec<_> = out["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["gitHubIssueNumber"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, [5, 3]);
    assert_eq!(out["page"]["total"], 3);
    let check = &out["meta"]["applied_check"];
    assert_eq!(check["login"], LOGIN);
    assert_eq!(check["applications"], 3);
    assert_eq!(check["excluded"], 2);
    // #3 has no cached comment check offline: it may be an application.
    assert_eq!(check["unconfirmed"], 1);
    assert_eq!(out["meta"]["partial"], true);
    assert_eq!(all["meta"]["partial"], false);
    let page_two = list(&["--exclude-applied", "--limit", "2", "--page", "2"]);
    let numbers: Vec<_> = page_two["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["gitHubIssueNumber"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, [1]);

    // Human output says what was left out.
    let human = fixture.run(&[
        "--offline",
        "issues",
        "--preset",
        "unassigned",
        "--exclude-applied",
    ]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("Applied: 2 issue(s) you applied to left out"),
        "{stdout}"
    );

    // A saved preset carries the option.
    let saved = fixture.run(&[
        "--json",
        "preset",
        "save",
        "mine",
        "--unassigned",
        "--no-pr",
        "--exclude-applied",
    ]);
    let saved = envelope(&saved, 0);
    assert_eq!(saved["data"][0]["filter"]["exclude_applied"], true);
    let config = fs::read_to_string(fixture.root.join("config.toml")).unwrap();
    assert!(config.contains("exclude_applied = true"), "{config}");
    let out = envelope(
        &fixture.run(&["--offline", "--json", "issues", "--preset", "mine"]),
        0,
    );
    assert_eq!(out["data"].as_array().unwrap().len(), 3);
    assert_eq!(out["meta"]["applied_check"]["excluded"], 2);
}

#[test]
fn exclude_applied_pages_include_all_eligible_rows_despite_state_drift() {
    let fixture = seeded("exclude-state-drift");
    let store = fixture.store();
    let now = Utc::now();
    cache_applications(
        &store,
        LOGIN,
        &[application("org/project", 5, "closed", &[])],
        now,
    )
    .unwrap();
    for number in 1..=5 {
        cache_comment_check(
            &store,
            LOGIN,
            "org/project",
            number,
            (number == 5).then_some(now),
            now,
        )
        .unwrap();
    }
    let list = |flags: &[&str]| {
        let mut args = vec![
            "--offline",
            "--json",
            "issues",
            "--preset",
            "unassigned",
            "--exclude-applied",
        ];
        args.extend(flags);
        let report = envelope(&fixture.run(&args), 0);
        assert_eq!(report["meta"]["partial"], false);
        report["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["gitHubIssueNumber"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let first = list(&["--limit", "2"]);
    let last = list(&["--limit", "2", "--page", "2"]);
    assert_eq!(first, [4, 3]);
    assert_eq!(last, [2, 1]);
    assert_eq!([first, last].concat(), list(&["--all"]));
}

#[test]
fn exclude_applied_explain_states_the_github_requests_without_making_any() {
    let fixture = seeded("exclude-applied-explain");
    let explain = |extra: &[&str]| {
        let mut command = fixture.command();
        command
            .args([
                "--json",
                "issues",
                "--preset",
                "unassigned",
                "--exclude-applied",
                "--explain",
            ])
            .args(extra)
            .env("GITHUB_TOKEN", "fixture-token");
        envelope(&command.output().unwrap(), 0)
    };
    // The search is cached and fresh; the page's comments take 1 request.
    let plan = explain(&[]);
    let cost = &plan["data"]["next_run"]["applied"];
    assert_eq!(
        cost,
        &json!({
            "requests": 1, "bound": "at_most", "identity": 0, "search": 0,
            "comments": 1, "cached": true, "authenticated": true, "login_known": true,
        })
    );
    // A single unauthenticated issue can consume three REST comment pages.
    let unauthenticated = envelope(
        &fixture.run(&[
            "--json",
            "issues",
            "--preset",
            "unassigned",
            "--exclude-applied",
            "--explain",
            "--limit",
            "1",
        ]),
        0,
    );
    let cost = &unauthenticated["data"]["next_run"]["applied"];
    assert_eq!(cost["authenticated"], false);
    assert_eq!(cost["comments"], 3);
    assert_eq!(cost["requests"], 3);
    assert_eq!(cost["bound"], "at_most");
    let offline = explain(&["--offline"]);
    assert_eq!(offline["data"]["next_run"]["applied"]["requests"], 0);
    let human = fixture
        .command()
        .args([
            "issues",
            "--preset",
            "unassigned",
            "--exclude-applied",
            "--explain",
        ])
        .env("GITHUB_TOKEN", "fixture-token")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("Applied check: at most 1 request"),
        "{stdout}"
    );
    // Without a token the cached login still serves: no note that one is needed.
    let human = fixture.run(&[
        "--offline",
        "issues",
        "--preset",
        "unassigned",
        "--exclude-applied",
        "--explain",
    ]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Applied check:"), "{stdout}");
    assert!(!stdout.contains("needs one to know your login"), "{stdout}");
}

#[test]
fn watch_list_marks_issues_the_user_applied_to() {
    let fixture = seeded("watch-applied");
    let store = fixture.store();
    let now = Utc::now();
    for id in [
        "wave-issue-2",
        "wave-issue-5",
        "wave-issue-1",
        "never-cached",
    ] {
        store.watch_add(id, None, now).unwrap();
    }
    drop(store);
    let out = envelope(
        &fixture.run(&["--offline", "--json", "watch", "list", "--applied"]),
        0,
    );
    let marks: Vec<_> = out["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["issue_id"].as_str().unwrap().to_owned(),
                row["applied"].clone(),
            )
        })
        .collect();
    let mark = |id: &str| {
        marks
            .iter()
            .find(|(known, _)| known == id)
            .unwrap()
            .1
            .clone()
    };
    assert_eq!(mark("wave-issue-2"), json!(true));
    assert_eq!(mark("wave-issue-5"), json!(false));
    // Nothing cached for #1 offline: unknown, and the result is partial.
    assert_eq!(mark("wave-issue-1"), Value::Null);
    assert_eq!(out["meta"]["partial"], true);
    // Each mark says what settled it; an issue with no cached GitHub
    // reference is unknown, and a warning says how to fill it in.
    let basis = |id: &str| {
        out["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["issue_id"] == id)
            .unwrap()["applied_basis"]
            .clone()
    };
    assert_eq!(basis("wave-issue-2"), "comments");
    assert_eq!(basis("wave-issue-1"), "unknown");
    assert_eq!(mark("never-cached"), Value::Null);
    assert_eq!(basis("never-cached"), "no_github_reference");
    let warnings = out["meta"]["warnings"].to_string();
    assert!(
        warnings.contains("1 watched issue(s) have no cached GitHub reference")
            && warnings.contains("dwave issue show never-cached"),
        "{warnings}"
    );

    // Without --applied the entries are unchanged.
    let plain = envelope(&fixture.run(&["--offline", "--json", "watch", "list"]), 0);
    assert!(plain["data"][0].get("applied").is_none());
    let human = fixture.run(&["--offline", "watch", "list", "--applied"]);
    assert!(String::from_utf8_lossy(&human.stdout).contains("[applied 2026-12-05]"));
}

#[test]
fn presets_without_exclude_applied_still_parse() {
    let fixture = Fixture::new("applied-old-preset");
    fs::write(
        fixture.root.join("config.toml"),
        "[presets.old]\nstate = \"open\"\nassigned = false\nrepos = []\nlabels = []\n",
    )
    .unwrap();
    let out = envelope(&fixture.run(&["--json", "preset", "list"]), 0);
    let old = out["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|preset| preset["name"] == "old")
        .unwrap();
    assert!(old["filter"].get("exclude_applied").is_none());
}

#[test]
fn a_github_check_supplies_the_applicants_without_reading_comments() {
    use wave_core::{
        applications::GhApplications,
        github::{cache_status, GhIssueStatus},
    };
    let fixture = seeded("exclude-applied-github");
    let store = fixture.store();
    let now = Utc::now();
    for number in 1..=5 {
        let mut status = GhIssueStatus::new("org/project", "open", [], []);
        // #3 shows the user's application among the comments GitHub read;
        // the rest show none, and every comment was read.
        let applicants = if number == 3 {
            vec![LOGIN.to_owned()]
        } else {
            vec![]
        };
        status.applications = Some(Box::new(GhApplications {
            count: applicants.len() as u64,
            applicants,
            first_at: None,
            latest_at: None,
            truncated: false,
        }));
        cache_status(&store, "org/project", number, Some(&status), now).unwrap();
    }
    drop(store);
    let out = envelope(
        &fixture.run(&[
            "--offline",
            "--json",
            "issues",
            "--preset",
            "unassigned",
            "--github",
            "--exclude-applied",
        ]),
        0,
    );
    let numbers: Vec<_> = out["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["gitHubIssueNumber"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, [5, 1]);
    let check = &out["meta"]["applied_check"];
    assert_eq!(
        (
            &check["excluded"],
            &check["confirmed"],
            &check["unconfirmed"]
        ),
        (&json!(2), &json!(1), &json!(0))
    );
}

#[test]
fn an_old_read_without_an_application_no_longer_keeps_a_search_hit_listed() {
    let list = |fixture: &Fixture, extra: &[&str]| {
        let mut args = vec![
            "--offline",
            "--json",
            "issues",
            "--preset",
            "unassigned",
            "--exclude-applied",
        ];
        args.extend(extra);
        envelope(&fixture.run(&args), 0)
    };
    let numbers = |out: &Value| -> Vec<u64> {
        out["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["gitHubIssueNumber"].as_u64().unwrap())
            .collect()
    };
    // Within github_ttl (30m) the read holds: #5 is only commented on, with
    // or without --group-by.
    let recent = seeded("exclude-applied-recent-read");
    for extra in [&[][..], &["--group-by", "repo"][..]] {
        let out = list(&recent, extra);
        let check = &out["meta"]["applied_check"];
        assert_eq!(check["excluded"], 2, "{extra:?}");
        assert_eq!(
            (&check["rechecked"], &check["assumed_applied"]),
            (&json!(0), &json!(0))
        );
    }
    assert_eq!(numbers(&list(&recent, &[])), [5, 3, 1]);

    // Two hours later the read is too old to trust, and offline cannot
    // repeat it: the search hit counts as an application, also in a rollup.
    let old = seeded_with_check_at("exclude-applied-old-read", Utc::now() - TimeDelta::hours(2));
    for extra in [&[][..], &["--group-by", "repo"][..]] {
        let out = list(&old, extra);
        let check = &out["meta"]["applied_check"];
        assert_eq!(check["excluded"], 3, "{extra:?}");
        assert_eq!(check["applications"], 4, "{extra:?}");
        assert_eq!(
            (&check["rechecked"], &check["assumed_applied"]),
            (&json!(0), &json!(1))
        );
        let warnings = out["meta"]["warnings"].to_string();
        assert!(
            warnings.contains("1 issue(s) GitHub search lists as applied to are left out")
                && warnings.contains("offline mode cannot read them again"),
            "{warnings}"
        );
    }
    assert_eq!(numbers(&list(&old, &[])), [3, 1]);
    // `dwave applied` keeps it as an application of unknown date.
    let applied = envelope(&old.run(&["--offline", "--json", "applied"]), 0);
    let row = applied["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["number"] == 5)
        .expect("org/project#5 is listed");
    assert_eq!(row["applied_at"], Value::Null);
    assert_eq!(row["slot_reason"], "unverified");
    assert_eq!(row["points_bucket"], Value::Null);
    assert_eq!(row["weighted_points"], 500);
    let summary = &applied["meta"]["applications"];
    assert_eq!(summary["points"]["pending"]["weighted_points"], 200);
    assert_eq!(
        summary["orgs"][0]["points"]["pending"]["weighted_points"],
        200
    );
    assert_eq!(applied["meta"]["partial"], true);
}

#[test]
fn applied_says_why_a_row_has_no_wave_details() {
    let fixture = seeded("applied-wave-lookup");
    // other/repo#7 is not cached, and offline it is not looked up.
    let out = envelope(&fixture.run(&["--offline", "--json", "applied"]), 0);
    assert_eq!(
        out["meta"]["applications"]["wave_lookup"],
        json!({"cached": 2, "fetched": 0, "not_in_wave": 0,
               "skipped_offline": 1, "skipped_budget": 0, "error": 0})
    );
    let warnings = out["meta"]["warnings"].to_string();
    assert!(
        warnings
            .contains("1 application(s) have no Wave ID or points (wave_lookup: skipped_offline)")
            && warnings.contains("rerun without --offline")
            && warnings.contains("dwave issue show other/repo#7"),
        "{warnings}"
    );
    // Offline alone does not make the result partial; the warning says why.
    assert_eq!(out["meta"]["partial"], false);
    let human = fixture.run(&["--offline", "applied"]);
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("Warning: 1 application(s) have no Wave ID or points"),
        "{stderr}"
    );

    // A lookup finds that the program's issues, all on one page, lack
    // other/repo#7: the row says so, in JSON and in the WAVE ID column, and
    // nothing is left to warn.
    let mut store = fixture.store();
    let lookup = Engine::new(&mut store, &Source::default(), EngineConfig::default())
        .issues_by_github("stellar", &[("other/repo".into(), 7)], Freshness::Default)
        .unwrap();
    assert_eq!(lookup.results[0].0, WaveLookup::NotInWave);
    drop(store);
    let out = envelope(&fixture.run(&["--offline", "--json", "applied"]), 0);
    let row = out["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["number"] == 7)
        .unwrap();
    assert_eq!(
        (&row["wave_lookup"], &row["wave_id"]),
        (&json!("not_in_wave"), &Value::Null)
    );
    assert_eq!(out["meta"]["applications"]["wave_lookup"]["not_in_wave"], 1);
    assert!(!out["meta"]["warnings"].to_string().contains("wave_lookup"));
    let human = fixture.run(&["--offline", "applied"]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let line = stdout
        .lines()
        .find(|line| line.contains("other/repo#7"))
        .unwrap();
    assert!(line.contains("not in Wave"), "{stdout}");
}
