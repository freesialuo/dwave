//! End-of-wave review from synthetic applications and Wave records.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command};
use wave_core::{
    applied::{cache_applications, cache_comment_check, Application},
    engine::{Engine, EngineConfig, Freshness},
    source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    store::Store,
};

const USER: &str = "demo-user";
const REPO: &str = "sample/widgets";

struct Schedule;

impl WaveSource for Schedule {
    fn program(&self, slug: &str) -> anyhow::Result<Program> {
        Ok(json!({"id": "demo-id", "slug": slug}))
    }

    fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
        Ok(vec![json!({
            "id": "wave-7", "waveNumber": 7, "status": "ended",
            "startDate": "2024-05-01T00:00:00Z", "endDate": "2024-05-08T00:00:00Z",
        })])
    }

    fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> anyhow::Result<Page<Issue>> {
        unreachable!()
    }

    fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
        unreachable!()
    }
}

struct Fixture {
    root: PathBuf,
    store: Store,
    apps: Vec<Application>,
}

impl Fixture {
    fn new() -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "reconcile-{}-{:?}-{}",
            std::process::id(),
            std::thread::current().id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&root).unwrap();
        let mut store = Store::open(root.join("cache.db")).unwrap();
        let mut engine = Engine::new(&mut store, &Schedule, EngineConfig::default());
        engine.program("stellar", Freshness::Default).unwrap();
        engine.waves("demo-id", Freshness::Default).unwrap();
        Self {
            root,
            store,
            apps: Vec::new(),
        }
    }

    fn add(&mut self, number: u64, fields: Value) {
        self.add_at(number, fields, Utc::now(), Some("2024-05-01T00:00:00Z"));
    }

    fn add_at(
        &mut self,
        number: u64,
        fields: Value,
        fetched_at: DateTime<Utc>,
        date: Option<&str>,
    ) {
        let state = fields["state"].as_str().unwrap_or("open");
        self.apps.push(Application {
            repo: REPO.into(),
            number,
            title: format!("Issue {number}"),
            state: state.into(),
            assignees: vec![USER.into()],
            url: None,
            updated_at: Some(fetched_at),
            applied_at: None,
        });
        if let Some(date) = date {
            self.comment(number, date);
        }
        if !fields.is_null() {
            let mut issue = json!({
                "id": format!("issue-{number}"), "waveProgramId": "demo-id",
                "gitHubIssueNumber": number, "repo": {"gitHubRepoFullName": REPO},
                "assignedApplicant": USER, "state": state, "points": 100
            });
            issue
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            self.store.upsert_issue(&issue, fetched_at).unwrap();
        }
    }

    fn comment(&self, number: u64, date: &str) {
        cache_comment_check(
            &self.store,
            USER,
            REPO,
            number,
            Some(date.parse().unwrap()),
            Utc::now(),
        )
        .unwrap();
    }

    fn search(&self, at: DateTime<Utc>) {
        cache_applications(&self.store, USER, &self.apps, at).unwrap();
    }

    fn run(&self, args: &[&str], code: i32) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.root)
            .env("DWAVE_CONFIG", self.root.join("config.toml"))
            .env("DWAVE_DB", self.root.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.root)
            .args(["--offline", "applied", "--user", USER])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn report(&self) -> Value {
        let out = self.run(&["--wave", "7", "--json", "--reconcile"], 0);
        let result: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(result["schema"], "dwave/v1");
        assert_eq!(result["meta"]["requests"], 0);
        result
    }
}

fn row(result: &Value, number: u64) -> &Value {
    result["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["number"] == number)
        .unwrap()
}

#[test]
fn counts_awards_including_zero_separately_from_completion_and_open_work() {
    let mut fixture = Fixture::new();
    fixture.add(
        1,
        json!({"state":"closed", "pointsEarned":0, "resolvedInWave":7}),
    );
    fixture.add(
        2,
        json!({"state":"closed", "assignedApplicant":null, "pointsEarned":2.5}),
    );
    fixture.add(
        3,
        json!({
            "state":"closed", "completedAt":"2024-05-06T11:12:13Z",
            "prLink":"https://github.com/sample/widgets/pull/9"
        }),
    );
    fixture.add(
        4,
        json!({"state":"closed", "resolvedInWave":{"id":"wave-7"}}),
    );
    fixture.add(5, json!({"points":null}));
    fixture.add_at(
        6,
        json!({"pointsEarned":200}),
        Utc::now(),
        Some("2024-05-08T00:00:00Z"),
    );
    fixture.search(Utc::now());
    let out = fixture.report();
    let summary = &out["meta"]["applications"]["reconciliation"];
    assert_eq!(out["meta"]["partial"], false);
    assert_eq!(
        summary,
        &json!({
            "wave_number":7, "awarded":2, "points_earned":2.5,
            "completed_unconfirmed":2, "open":1, "ambiguous":0
        })
    );
    assert_eq!(out["data"].as_array().unwrap().len(), 5);
    assert_eq!(row(&out, 1)["reconciliation"], "awarded");
    assert_eq!(row(&out, 1)["points_earned"], 0);
    assert_eq!(row(&out, 3)["reconciliation"], "completed_unconfirmed");
    assert_eq!(
        row(&out, 3)["evidence_url"],
        "https://github.com/sample/widgets/issues/3"
    );
    assert_eq!(
        row(&out, 3)["pr_url"],
        "https://github.com/sample/widgets/pull/9"
    );
    assert_eq!(row(&out, 5)["reconciliation"], "open");
    let text = fixture.run(&["--wave", "7", "--reconcile"], 0);
    assert!(text.contains("0 points"));
    assert!(text.contains("https://github.com/sample/widgets/pull/9"));
    let lines = fixture.run(&["--wave", "7", "--ndjson", "--reconcile"], 0);
    assert_eq!(lines.lines().count(), 5);
    for line in lines.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        assert_eq!(entry["data"].as_array().unwrap().len(), 1);
        assert_eq!(&entry["meta"]["applications"]["reconciliation"], summary);
    }
    let ordinary: Value =
        serde_json::from_str(&fixture.run(&["--wave", "7", "--json"], 0)).unwrap();
    assert!(ordinary["meta"]["applications"]
        .get("reconciliation")
        .is_none());
    assert!(row(&ordinary, 1).get("reconciliation").is_none());
}

#[test]
fn other_waves_uncertain_owners_and_closed_issues_cannot_prove_an_award_or_completion() {
    let mut fixture = Fixture::new();
    fixture.add(
        1,
        json!({"pointsEarned":20, "resolvedInWave":{"id":"wave-6"}}),
    );
    fixture.add(
        2,
        json!({"resolvedInWave":{"waveNumber":8}, "state":"closed"}),
    );
    fixture.add(
        3,
        json!({"assignedApplicant":"someone-else", "pointsEarned":20}),
    );
    fixture.add(
        4,
        json!({"assignedApplicant":null, "assignees":["someone-else"], "pointsEarned":20}),
    );
    fixture.add(
        5,
        json!({"state":"closed", "prLink":"https://github.com/sample/widgets/issues/1"}),
    );
    fixture.add(6, json!({"pointsEarned":"50"}));
    fixture.add(7, json!({"state":"cancelled"}));
    fixture.add(8, json!({"assignedApplicant":null}));
    fixture.apps.last_mut().unwrap().assignees.clear();
    fixture.search(Utc::now());
    let out = fixture.report();
    let summary = &out["meta"]["applications"]["reconciliation"];
    assert_eq!(summary["ambiguous"], 8);
    assert!(summary["points_earned"].is_null());
    assert_eq!(row(&out, 1)["reconciliation_reason"], "resolved_elsewhere");
    assert_eq!(
        row(&out, 3)["reconciliation_reason"],
        "ownership_unconfirmed"
    );
    assert_eq!(
        row(&out, 5)["reconciliation_reason"],
        "completion_unconfirmed"
    );
    assert!(row(&out, 5)["pr_url"].is_null());
    assert_eq!(row(&out, 6)["reconciliation_reason"], "invalid_award");
    assert_eq!(row(&out, 7)["reconciliation_reason"], "cancelled");
}

#[test]
fn partial_reads_preserve_known_zero_but_do_not_turn_stale_data_into_awards() {
    let mut fixture = Fixture::new();
    fixture.add(1, json!({"pointsEarned":0}));
    fixture.add(2, Value::Null);
    let now = Utc::now();
    let old = now - TimeDelta::days(1);
    fixture.add_at(
        3,
        json!({"pointsEarned":100}),
        old,
        Some("2024-05-02T00:00:00Z"),
    );
    fixture.add_at(4, json!({"pointsEarned":100}), now, None);
    fixture.search(old);
    let out = fixture.report();
    assert_eq!(
        out["meta"]["applications"]["reconciliation"]["ambiguous"],
        4
    );
    assert!(out["meta"]["applications"]["reconciliation"]["points_earned"].is_null());
    assert!(out["meta"]["applications"]["points"]["earned"].is_null());
    fixture.search(now);
    let out = fixture.report();
    assert_eq!(out["meta"]["partial"], true);
    assert_eq!(
        out["meta"]["applications"]["reconciliation"]["points_earned"],
        0
    );
    assert_eq!(row(&out, 2)["reconciliation_reason"], "no_wave_issue");
    assert_eq!(
        row(&out, 3)["reconciliation_reason"],
        "wave_refresh_fallback"
    );
    assert!(row(&out, 3)["points_earned"].is_null());
    assert_eq!(row(&out, 4)["reconciliation_reason"], "undated_application");
}

#[test]
fn reconciliation_requires_a_wave_and_is_separate_from_change_tracking() {
    let fixture = Fixture::new();
    fixture.run(&["--reconcile"], 2);
    fixture.run(&["--wave", "7", "--reconcile", "--changes"], 2);
}
