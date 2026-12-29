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
        self.add_in(REPO, number, fields, fetched_at, date);
    }

    fn add_in(
        &mut self,
        repo: &str,
        number: u64,
        fields: Value,
        fetched_at: DateTime<Utc>,
        date: Option<&str>,
    ) {
        let state = fields["state"].as_str().unwrap_or("open");
        self.apps.push(Application {
            repo: repo.into(),
            number,
            title: format!("Issue {number}"),
            state: state.into(),
            assignees: vec![USER.into()],
            url: None,
            updated_at: Some(fetched_at),
            applied_at: None,
        });
        if let Some(date) = date {
            self.comment_in(repo, number, date);
        }
        if !fields.is_null() {
            let mut issue = json!({
                "id": format!("{repo}-{number}"), "waveProgramId": "demo-id",
                "gitHubIssueNumber": number, "repo": {"gitHubRepoFullName": repo},
                "assignedApplicant": USER, "state": state, "points": 100
            });
            issue
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            self.store.upsert_issue(&issue, fetched_at).unwrap();
        }
    }

    fn comment_in(&self, repo: &str, number: u64, date: &str) {
        cache_comment_check(
            &self.store,
            USER,
            repo,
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

impl Fixture {
    /// Replaces an issue with a later observation of it.
    fn update(&mut self, number: u64, fields: Value) {
        self.apps.retain(|app| app.number != number);
        self.add(number, fields);
    }

    fn save(&self, name: &str, report: &Value) {
        fs::write(self.root.join(name), report.to_string()).unwrap();
    }

    /// Compares the saved `before.json` and `after.json` with no usable cache
    /// or configuration.
    fn diff(&self, args: &[&str], code: i32) -> (String, String) {
        let untouched = self.root.join("absent");
        let out = Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.root)
            .env("DWAVE_CONFIG", untouched.join("config.toml"))
            .env("DWAVE_DB", untouched.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.root)
            .args(["awards", "diff", "before.json", "after.json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert!(!untouched.exists());
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    fn diff_json(&self) -> Value {
        let report: Value = serde_json::from_str(&self.diff(&["--json"], 0).0).unwrap();
        assert_eq!(report["schema"], "dwave/v1");
        assert_eq!(report["meta"]["requests"], 0);
        report
    }
}

fn changes(report: &Value) -> Vec<Value> {
    let rows = report["data"].as_array().unwrap().iter();
    rows.map(|row| {
        json!([
            row["number"],
            row["type"],
            row["from"],
            row["to"],
            row["previous"]
        ])
    })
    .collect()
}

#[test]
fn saved_reports_show_late_awards_and_corrections_that_cancel_out() {
    let mut fixture = Fixture::new();
    let done = json!({"state":"closed", "completedAt":"2024-05-06T11:12:13Z"});
    let award = |points: u64| json!({"state":"closed", "pointsEarned":points});
    fixture.add(1, done);
    fixture.add(2, award(100));
    fixture.add(3, award(50));
    fixture.search(Utc::now());
    let first = fixture.report();
    fixture.update(1, award(0));
    fixture.search(Utc::now());
    let second = fixture.report();
    fixture.update(1, award(100));
    fixture.update(2, award(0));
    fixture.search(Utc::now());
    let third = fixture.report();

    fixture.save("before.json", &first);
    fixture.save("after.json", &second);
    let zero = fixture.diff_json();
    assert_eq!(
        changes(&zero),
        [json!([
            1,
            "award_recorded",
            null,
            0,
            "completed_unconfirmed"
        ])]
    );
    assert_eq!(zero["data"][0]["repo"], REPO);
    assert_eq!(
        zero["data"][0]["evidence_url"],
        "https://github.com/sample/widgets/issues/1"
    );
    assert_eq!(zero["meta"]["partial"], false);
    assert_eq!(zero["meta"]["program"], "stellar");
    assert_eq!(zero["meta"]["awards"]["wave_number"], 7);
    assert_eq!(zero["meta"]["awards"]["unchanged"], 2);

    // Both reports total 150 points.
    fixture.save("before.json", &second);
    fixture.save("after.json", &third);
    let total = |report: &Value| report["meta"]["applications"]["reconciliation"].clone();
    assert_eq!(total(&second), total(&third));
    let expected = [
        json!([1, "award_corrected", 0, 100, "awarded"]),
        json!([2, "award_corrected", 100, 0, "awarded"]),
    ];
    assert_eq!(changes(&fixture.diff_json()), expected);
    let (text, _) = fixture.diff(&[], 0);
    assert!(text.contains("sample/widgets#1  award corrected  0 → 100  https://"));
    assert!(text.contains("sample/widgets#2  award corrected  100 → 0  https://"));
    let (lines, _) = fixture.diff(&["--ndjson"], 0);
    let lines: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(changes(&lines[1]), expected[1..]);

    // Order, letter case and number formatting are not changes.
    let mut same = third.clone();
    same["data"].as_array_mut().unwrap().reverse();
    for row in same["data"].as_array_mut().unwrap() {
        row["repo"] = json!("Sample/Widgets");
        row["points_earned"] = json!(row["points_earned"].as_f64());
    }
    same["meta"]["applications"]["login"] = json!("Demo-User");
    fixture.save("before.json", &same);
    let same = fixture.diff_json();
    assert_eq!(same["data"], json!([]));
    assert_eq!(same["meta"]["awards"]["unchanged"], 3);
    assert_eq!(same["meta"]["awards"]["unresolved"], json!([]));
    let (text, _) = fixture.diff(&[], 0);
    assert!(text.contains("No confirmed award changes."));
}

#[test]
fn diff_preserves_integer_corrections_and_handles_bom_encoded_exports() {
    let mut f = Fixture::new();
    let old = 1u64 << 53;
    f.add(1, json!({"state":"closed", "pointsEarned":old}));
    f.search(Utc::now());
    let before = f.report();
    f.update(1, json!({"state":"closed", "pointsEarned":old + 1}));
    f.search(Utc::now());
    f.save("after.json", &f.report());
    let json = before.to_string();
    let path = f.root.join("before.json");
    fs::write(
        &path,
        [b"\xef\xbb\xbf".as_slice(), json.as_bytes()].concat(),
    )
    .unwrap();
    let report = f.diff_json();
    assert_eq!(
        changes(&report),
        [json!([1, "award_corrected", old, old + 1, "awarded"])]
    );
    let utf16: Vec<_> = [0xff, 0xfe]
        .into_iter()
        .chain(json.encode_utf16().flat_map(u16::to_le_bytes))
        .collect();
    fs::write(path, utf16).unwrap();
    assert!(f.diff(&[], 2).1.contains("Resave the file as UTF-8"));
}

#[test]
fn missing_or_ambiguous_evidence_is_unresolved_rather_than_a_lost_award() {
    let mut fixture = Fixture::new();
    fixture.add(1, json!({"state":"closed", "pointsEarned":100}));
    fixture.add(2, json!({"state":"closed", "pointsEarned":50}));
    fixture.add(3, json!({}));
    fixture.search(Utc::now());
    fixture.save("before.json", &fixture.report());
    fixture.apps.retain(|app| app.number == 1);
    fixture.update(
        1,
        json!({"state":"closed", "pointsEarned":100, "resolvedInWave":8}),
    );
    fixture.add(4, json!({"state":"closed", "pointsEarned":5}));
    fixture.search(Utc::now());
    fixture.save("after.json", &fixture.report());
    let report = fixture.diff_json();
    assert_eq!(
        changes(&report),
        [json!([4, "award_recorded", null, 5, "missing"])]
    );
    assert_eq!(report["meta"]["partial"], true);
    let unresolved: Vec<_> = report["meta"]["awards"]["unresolved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            json!([
                row["number"],
                row["last_confirmed"],
                row["status"],
                row["reason"]
            ])
        })
        .collect();
    assert_eq!(
        unresolved,
        [
            json!([1, 100, "ambiguous", "resolved_elsewhere"]),
            json!([2, 50, "missing", null]),
            json!([3, null, "missing", null]),
        ]
    );
    let (text, warnings) = fixture.diff(&[], 0);
    assert!(text.contains("sample/widgets#2  missing  last confirmed 50"));
    assert!(text.contains("sample/widgets#3  missing  last confirmed unknown"));
    assert!(warnings.contains("does not show that points were lost"));
}

#[test]
fn saved_reports_must_be_complete_and_share_one_scope() {
    let mut fixture = Fixture::new();
    fixture.add(1, json!({"state":"closed", "pointsEarned":100}));
    fixture.add(2, json!({}));
    fixture.search(Utc::now());
    let good = fixture.report();
    fixture.save("before.json", &good);
    let rejects = |edit: &dyn Fn(&mut Value), message: &str| {
        let mut report = good.clone();
        edit(&mut report);
        fixture.save("after.json", &report);
        let (_, error) = fixture.diff(&[], 2);
        assert!(error.contains(message), "{error}");
    };
    rejects(
        &|r| r["meta"]["applications"]["login"] = json!("other"),
        "different accounts",
    );
    rejects(
        &|r| r["meta"]["program"] = json!("other"),
        "different programs",
    );
    rejects(
        &|r| r["meta"]["applications"]["reconciliation"]["wave_number"] = json!(8),
        "different waves (7 and 8)",
    );
    rejects(&|r| r["schema"] = json!("dwave/v2"), "not a dwave/v1");
    rejects(&|r| r["meta"]["partial"] = json!(true), "--fresh");
    rejects(
        &|r| {
            let mut copy = r["data"][0].clone();
            copy["repo"] = json!("SAMPLE/widgets");
            r["data"].as_array_mut().unwrap().push(copy);
        },
        "is listed more than once",
    );
    // A single NDJSON record, and an award without its value.
    rejects(
        &|r| {
            r["data"].as_array_mut().unwrap().pop();
        },
        "the summary does not match",
    );
    rejects(
        &|r| {
            for row in r["data"].as_array_mut().unwrap() {
                row["points_earned"] = Value::Null;
            }
        },
        "without a points_earned number",
    );

    let ordinary = fixture.run(&["--wave", "7", "--json"], 0);
    fs::write(fixture.root.join("after.json"), ordinary).unwrap();
    assert!(fixture
        .diff(&[], 2)
        .1
        .contains("not a reconciliation report"));
    let lines = fixture.run(&["--wave", "7", "--ndjson", "--reconcile"], 0);
    fs::write(fixture.root.join("after.json"), lines).unwrap();
    assert!(fixture
        .diff(&[], 2)
        .1
        .contains("--wave N --reconcile --json"));
    fs::remove_file(fixture.root.join("after.json")).unwrap();
    assert!(fixture.diff(&[], 1).1.contains("cannot read after.json"));

    fixture.save("after.json", &good);
    let error = fixture.diff(&["--program", "other"], 2).1;
    assert!(error.contains("--program other does not match"));
    let mut newer = good.clone();
    // A newer search in the first report can accompany older Wave evidence.
    newer["meta"]["as_of"] = json!("2099-01-01T00:00:00Z");
    for row in newer["data"].as_array_mut().unwrap() {
        row["wave_fetched_at"] = json!("2024-05-08T00:00:00Z");
    }
    fixture.save("before.json", &newer);
    let warning = fixture.diff(&[], 0).1;
    assert!(warning.contains("older GitHub application search"));
    assert!(!warning.contains("Pass the older report first"));
}

#[test]
fn summary_groups_distinct_issues_and_separates_awards_from_estimates() {
    let mut f = Fixture::new();
    let now = Utc::now();
    let mut add = |repo, number, login: Option<&str>, fields| {
        f.add_in(repo, number, fields, now, Some("2024-05-02T00:00:00Z"));
        f.apps.last_mut().unwrap().assignees = login.into_iter().map(String::from).collect();
    };
    add(
        "Team/B",
        1,
        Some(USER),
        json!({"state":"closed","pointsEarned":2.5}),
    );
    add(
        "TEAM/a",
        2,
        None,
        json!({"assignedApplicant":null, "pointsMultiplier":2}),
    );
    add(
        "team/A",
        1,
        Some("other"),
        json!({"assignedApplicant":"other"}),
    );
    add(
        "team/b",
        2,
        Some(USER),
        json!({"completedAt":"2024-05-04T00:00:00Z"}),
    );
    add("Else/C", 1, Some(USER), json!({"pointsEarned":0}));
    add(
        "else/C",
        2,
        Some("other"),
        json!({"assignedApplicant":"other","pointsEarned":500}),
    );
    add(
        "else/C",
        3,
        None,
        json!({"assignedApplicant":{"id":"unknown"}}),
    );
    add(
        "Team/B",
        3,
        Some(USER),
        json!({"points":11,"pointsMultiplier":3}),
    );
    let mut duplicate = f.apps[0].clone();
    duplicate.repo = "team/b".into();
    f.apps.push(duplicate);
    f.search(now);
    let run = |format| f.run(&["--wave", "7", "--summary", format], 0);
    let report: Value = serde_json::from_str(&run("--json")).unwrap();
    let meta = &report["meta"];
    assert_eq!(meta["requests"], 0);
    assert_eq!(meta["partial"], false);
    assert_eq!(meta["applications"]["login"], USER);
    assert_eq!(meta["applications"]["wave_number"], 7);
    let rows = report["data"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0]["repo"], "else/c");
    assert_eq!(rows[0]["points"]["earned"], 0);
    assert_eq!(rows[1]["level"], "organization");
    assert_eq!(rows[1]["org"], "else");
    assert_eq!(rows[1]["uncertain"], 1);
    assert_eq!(rows[2]["repo"], "team/a");
    assert_eq!(rows[2]["waiting"], 1);
    assert_eq!(rows[2]["assigned_elsewhere"], 1);
    assert!(rows[2]["points"]["earned"].is_null());
    assert_eq!(rows[3]["repo"], "team/b");
    assert_eq!(rows[3]["assigned"], 3);
    assert_eq!(rows[4]["org"], "team");
    assert_eq!(rows[4]["applications"], 5);
    let total = &rows[5];
    assert_eq!(total["level"], "wave");
    assert_eq!(total["applications"], 8);
    assert_eq!(total["assigned"], 4);
    assert_eq!(total["assigned_elsewhere"], 2);
    assert_eq!(total["waiting"], 1);
    assert_eq!(total["awarded"], 2);
    assert_eq!(total["completed_unconfirmed"], 1);
    assert_eq!(total["uncertain"], 1);
    assert_eq!(total["points"]["earned"], 2.5);
    assert_eq!(total["points"]["assigned"]["weighted_points"], 33);
    assert_eq!(total["points"]["pending"]["weighted_points"], 200);
    let lines: Vec<Value> = run("--ndjson")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["data"][0].clone())
        .collect();
    assert_eq!(&lines, rows);
    let text = f.run(&["--wave", "7", "--summary"], 0);
    for expected in [USER, "Wave 7", "team/a", "team/b", "2.5", "200", "33"] {
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn summary_keeps_empty_and_partial_wave_totals() {
    let mut f = Fixture::new();
    let summary = |f: &Fixture| {
        serde_json::from_str::<Value>(&f.run(&["--wave", "7", "--summary", "--json"], 0)).unwrap()
    };
    f.search(Utc::now());
    let empty = summary(&f);
    assert_eq!(empty["data"].as_array().unwrap().len(), 1);
    assert_eq!(empty["data"][0]["applications"], 0);
    assert!(empty["data"][0]["points"]["earned"].is_null());
    f.add(1, Value::Null);
    f.add(2, json!({"pointsEarned":0}));
    f.search(Utc::now());
    let partial = summary(&f);
    let reconciliation = f.report();
    assert_eq!(partial["meta"]["partial"], true);
    assert_eq!(
        partial["meta"]["warnings"],
        reconciliation["meta"]["warnings"]
    );
    assert_eq!(partial["meta"]["requests"], 0);
    assert_eq!(partial["data"][2]["points"]["earned"], 0);
    assert_eq!(partial["data"][2]["uncertain"], 1);
    f.run(&["--summary"], 2);
    for other in ["--changes", "--reconcile", "--timeline"] {
        f.run(&["--summary", "--wave", "7", other], 2);
    }
}
