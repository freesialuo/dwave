//! Repository activity against a synthetic Wave scope and GitHub timelines.
//! Every CLI invocation is offline with an isolated database and config.

mod timeline;

use anyhow::{bail, Result};
use chrono::{TimeDelta, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use wave_core::{
    engine::{Engine, EngineConfig, Freshness, ListingOptions},
    filter::Filter,
    github::activity::cache_activity,
    source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    store::Store,
};

const REPO: &str = "org/project";

struct Source(Vec<Issue>);

impl WaveSource for Source {
    fn program(&self, slug: &str) -> Result<Program> {
        Ok(json!({"slug": slug, "id": "program"}))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Wave>> {
        let now = Utc::now();
        Ok(vec![
            json!({"id": "wave-1", "waveNumber": 1, "status": "ended",
                "startDate": "2020-01-01T00:00:00Z", "endDate": "2020-01-08T00:00:00Z"}),
            json!({"id": "wave-2", "waveNumber": 2, "status": "active",
                "startDate": now - TimeDelta::days(1), "endDate": now + TimeDelta::days(1)}),
            json!({"waveNumber": 3, "status": "upcoming",
                "startDate": now + TimeDelta::days(2), "endDate": now + TimeDelta::days(9)}),
            json!({"waveNumber": 4, "startDate": "2020-01-01T00:00:00Z", "endDate": "invalid"}),
            json!({"waveNumber": 5, "status": "ended",
                "startDate": now - TimeDelta::days(7), "endDate": now}),
        ])
    }

    fn issues_page(&self, query: &RemoteQuery, _: Option<&str>) -> Result<Page<Issue>> {
        assert!(query.state.is_none());
        Ok(Page {
            data: self.0.clone(),
            total: Some(self.0.len() as u64),
            next_cursor: None,
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Issue>> {
        bail!("no single-issue lookups")
    }
}

fn issue(id: &str, number: u64, state: &str) -> Issue {
    json!({
        "waveProgramId": "program", "id": id, "state": state,
        "repo": {"id": "project", "gitHubRepoFullName": REPO},
        "gitHubIssueNumber": number, "updatedAt": "2020-01-10T00:00:00Z"
    })
}

struct Fixture(PathBuf);

impl Fixture {
    fn seed(rows: Option<Vec<Issue>>) -> Result<(Self, Store)> {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "activity-{}-{:?}-{}",
            std::process::id(),
            std::thread::current().id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&root)?;
        let mut store = Store::open(root.join("cache.db"))?;
        let list = rows.is_some();
        let source = Source(rows.unwrap_or_default());
        let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
        engine.program("stellar", Freshness::Default)?;
        if list {
            engine.list(
                "stellar",
                &Filter {
                    state: None,
                    ..Filter::default()
                },
                ListingOptions {
                    all: true,
                    ..ListingOptions::default()
                },
            )?;
        }
        // Wave 5 ends between the Wave listing and the GitHub observations.
        engine.waves("program", Freshness::Default)?;
        Ok((Self(root), store))
    }

    fn run(&self, repo: &str, wave: &str, format: &[&str]) -> Output {
        self.mode("--activity", repo, wave, format)
    }

    fn mode(&self, mode: &str, repo: &str, wave: &str, format: &[&str]) -> Output {
        self.command()
            .args(["repos", "--offline", mode, "--repo", repo, "--wave", wave])
            .args(format)
            .output()
            .unwrap()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dwave"));
        command
            .current_dir(&self.0)
            .env("DWAVE_CONFIG", self.0.join("config.toml"))
            .env("DWAVE_DB", self.0.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.0);
        command
    }

    fn read(&self, wave: &str, format: &str) -> Value {
        let result = self.run(REPO, wave, &[format]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["schema"], "dwave/v1");
        assert_eq!(report["meta"]["requests"], 0);
        report
    }
}

fn event(kind: &str, login: &str, time: &str) -> Value {
    json!({"__typename": kind, "assignee": {"login": login}, "createdAt": time})
}

#[test]
fn triage_requires_one_repository_and_wave_and_distinguishes_missing_scope() -> Result<()> {
    for (rows, partial) in [(None, true), (Some(vec![]), false)] {
        let (fixture, _store) = Fixture::seed(rows)?;
        for wave in ["current", "2"] {
            let result = fixture.mode("--triage", REPO, wave, &["--json"]);
            assert!(result.status.success(), "{result:?}");
            let report: Value = serde_json::from_slice(&result.stdout)?;
            assert_eq!(report["meta"]["partial"], partial, "{report}");
            assert_eq!(report["meta"]["requests"], 0);
            assert_eq!(report["data"]["wave_number"], 2);
            assert_eq!(report["data"]["issues"], json!([]));
            assert_eq!(report["data"]["counts"], json!({}));
            assert_eq!(report["data"]["ended"], false);
        }
        for extra in ["--activity", "--health", "--candidates"] {
            let output = fixture.mode("--triage", REPO, "current", &[extra]);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
        }
    }
    Ok(())
}

#[test]
fn triage_groups_distinct_issues_and_preserves_evidence_offline() -> Result<()> {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    let mut completed = issue("finished", 4, "closed");
    completed["pointsEarned"] = json!(0);
    let mut late = issue("late", 5, "open");
    late["createdAt"] = json!("2020-01-08T00:00:00Z");
    let mut settled = issue("settled", 6, "closed");
    settled["completedAt"] = json!("2019-12-31T23:59:59Z");
    let mut carry = issue("older", 2, "open");
    carry["createdAt"] = json!("2019-12-01T00:00:00Z");
    completed["resolvedInWave"] = json!({"waveNumber":1});
    let (fixture, store) = Fixture::seed(Some(vec![
        issue(id, 1, "open"),
        carry,
        issue("unseen", 3, "open"),
        completed,
        late,
        settled,
    ]))?;
    for (number, dates) in [
        (1, vec!["2020-01-01T00:01:00Z", "2020-01-01T00:00:00Z"]),
        (2, vec!["2019-12-31T23:59:59Z"]),
    ] {
        cache_activity(&store, REPO, number, &triage_node(&dates), Utc::now())?;
    }
    let read = |format| -> Result<Value> {
        let result = fixture.mode("--triage", REPO, "1", &[format]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(serde_json::from_slice(&result.stdout)?)
    };
    let report = read("--json")?;
    assert_eq!(report, read("--ndjson")?);
    assert_eq!(report["schema"], "dwave/v1");
    assert_eq!(report["meta"]["requests"], 0);
    assert_eq!(report["meta"]["partial"], true);
    let data = &report["data"];
    let rows = data["issues"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(data["verified_issues"], 4);
    assert_eq!(data["observed_issues"], 2);
    assert!(rows[3]["observed_at"].is_null());
    assert_eq!(data["excluded_issues"], 2);
    let current = fixture.mode("--triage", REPO, "current", &["--json"]);
    let current: Value = serde_json::from_slice(&current.stdout)?;
    assert_eq!(current["data"]["excluded_issues"], 2);
    for (row, group) in
        rows.iter()
            .zip(["awaiting_assignment", "prior_only", "unknown", "completed"])
    {
        assert_eq!(row["group"], group);
        assert_eq!(data["counts"][group], 1);
    }
    assert_eq!(
        rows[0]["wave_url"],
        format!("https://www.drips.network/wave/stellar/issues/{id}")
    );
    assert_eq!(
        rows[0]["github_url"],
        "https://github.com/org/project/issues/1"
    );
    assert_eq!(rows[0]["wait_seconds"], 604800);
    assert_eq!(data["seconds_remaining"], 0);
    assert_eq!(data["due_soon"], 0);
    let human = fixture.mode("--triage", REPO, "1", &[]);
    let text = String::from_utf8(human.stdout)?;
    assert!(text.contains("GitHub history for 2 of 4 issues"), "{text}");
    assert!(
        text.contains("Groups include every verified Wave issue, even without GitHub history"),
        "{text}"
    );
    assert!(text.contains("completed  1"), "{text}");
    assert!(
        text.contains(id) && text.contains("awaiting_assignment") && text.contains("ended"),
        "{text}"
    );
    Ok(())
}

#[test]
fn triage_separates_applications_from_before_and_after_a_past_wave() -> Result<()> {
    let before = "2019-12-31T23:59:59Z";
    let end = "2020-01-08T00:00:00Z";
    let (fixture, store) = Fixture::seed(Some(
        (1..=5)
            .map(|n| issue(&format!("issue-{n}"), n, "open"))
            .collect(),
    ))?;
    for (number, dates) in [
        (1, vec![before]),
        (2, vec![end]),
        (3, vec![before, end]),
        (4, vec![]),
        (5, vec!["2020-01-07T23:59:59Z", end]),
    ] {
        cache_activity(&store, REPO, number, &triage_node(&dates), Utc::now())?;
    }
    let output = fixture.mode("--triage", REPO, "1", &["--json"]);
    let report: Value = serde_json::from_slice(&output.stdout)?;
    let seen: Vec<_> = report["data"]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["applications"].as_str().unwrap(),
                row["group"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("prior_only", "prior_only"),
            ("applied_later", "applied_later"),
            ("applied_later", "applied_later"),
            ("none", "no_applications"),
            ("current", "awaiting_assignment"),
        ]
    );
    assert_eq!(report["data"]["counts"]["applied_later"], 2);
    let human = fixture.mode("--triage", REPO, "1", &[]);
    let text = String::from_utf8(human.stdout)?;
    assert!(
        text.contains("#2  applied_later · applications applied_later"),
        "{text}"
    );
    Ok(())
}

#[test]
fn triage_dates_completion_that_happened_in_another_wave() -> Result<()> {
    let rows = [
        (json!({"waveNumber": 2}), Value::Null),
        (json!(2), Value::Null),
        (json!({"id": "wave-2"}), Value::Null),
        (json!({"id": "wave-unlisted"}), Value::Null),
        (json!({"waveNumber": 1}), json!("2020-01-07T10:00:00Z")),
        (Value::Null, json!("2020-01-09T10:00:00Z")),
        (json!({"id": "wave-1"}), Value::Null),
    ];
    let rows = (1..).zip(rows).map(|(n, (resolved, completed))| {
        let mut issue = issue(&format!("issue-{n}"), n, "closed");
        issue["resolvedInWave"] = resolved;
        issue["completedAt"] = completed;
        issue
    });
    let (fixture, _store) = Fixture::seed(Some(rows.collect()))?;
    let read = |wave, format| -> Result<Value> {
        let output = fixture.mode("--triage", REPO, wave, &[format]);
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let report = read("1", "--json")?;
    assert_eq!(report, read("1", "--ndjson")?);
    assert_eq!(report["data"]["counts"], json!({"completed": 7}));
    let column = |name: &str| -> Vec<Value> {
        let rows = report["data"]["issues"].as_array().unwrap();
        rows.iter().map(|row| row[name].clone()).collect()
    };
    assert_eq!(
        json!(column("resolved_wave_number")),
        json!([2, 2, 2, null, 1, null, 1])
    );
    assert_eq!(
        json!(column("completed_at")),
        json!([
            null,
            null,
            null,
            null,
            "2020-01-07T10:00:00Z",
            "2020-01-09T10:00:00Z",
            null
        ])
    );
    let human = fixture.mode("--triage", REPO, "1", &[]);
    let text = String::from_utf8(human.stdout)?;
    assert_eq!(text.matches("resolved in Wave 2").count(), 3, "{text}");
    assert_eq!(text.matches("resolved in Wave").count(), 3, "{text}");
    assert_eq!(text.matches("completed 2020").count(), 1, "{text}");
    assert!(text.contains("completed 2020-01-09T10:00:00Z"), "{text}");
    // Every shape of an earlier resolution leaves the later wave's report.
    let current = read("current", "--json")?;
    assert_eq!(current["data"]["excluded_issues"], 3);
    Ok(())
}

#[test]
fn triage_keeps_unconfirmed_closure_apart_and_drops_foreign_mentions() -> Result<()> {
    let (fixture, store) = Fixture::seed(Some(vec![
        issue("closed", 1, "open"),
        issue("mentioned", 2, "open"),
    ]))?;
    let mut closed = triage_node(&[]);
    closed["state"] = json!("CLOSED");
    cache_activity(&store, REPO, 1, &closed, Utc::now())?;
    let mention = |repo: &str, closes: bool| {
        json!({"__typename": "CrossReferencedEvent", "willCloseTarget": closes, "source": {
            "__typename": "PullRequest", "url": format!("https://github.com/{repo}/pull/7"),
            "state": "OPEN", "isDraft": false, "reviewDecision": "APPROVED"
        }})
    };
    let mut mentioned = triage_node(&["2020-01-02T00:00:00Z"]);
    mentioned["links"]["nodes"] = json!([mention("other/tracker", false)]);
    cache_activity(&store, REPO, 2, &mentioned, Utc::now())?;
    let read = || -> Result<Value> {
        let output = fixture.mode("--triage", REPO, "1", &["--json"]);
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let report = read()?;
    let rows = &report["data"]["issues"];
    assert_eq!(rows[0]["group"], "closed_unconfirmed");
    assert_eq!(rows[0]["wave_completed"], false);
    assert_eq!(rows[1]["group"], "awaiting_assignment");
    assert_eq!(rows[1]["prs"], json!([]));
    // The same pull request counts once it says it closes the issue.
    mentioned["links"]["nodes"] = json!([mention("other/tracker", true)]);
    cache_activity(&store, REPO, 2, &mentioned, Utc::now())?;
    let report = read()?;
    let row = &report["data"]["issues"][1];
    assert_eq!(row["group"], "open_pr");
    assert_eq!(row["prs"][0]["closes"], true);
    Ok(())
}

#[test]
fn triage_shows_wave_titles_on_one_line_and_keeps_rows_without_one() -> Result<()> {
    let long = format!("  Añadir\npaginación\u{1b}[31m {}", "界".repeat(100));
    let titles = [
        json!("Fix the export button"),
        Value::Null,
        json!(" \n\t "),
        json!(long),
    ];
    let mut rows = vec![issue("absent", 5, "open")];
    for (n, title) in (1..).zip(&titles) {
        let mut row = issue(&format!("titled-{n}"), n, "open");
        row["title"] = title.clone();
        rows.push(row);
    }
    let (fixture, store) = Fixture::seed(Some(rows))?;
    for number in 1..=5 {
        let node = triage_node(&["2020-01-02T00:00:00Z"]);
        cache_activity(&store, REPO, number, &node, Utc::now())?;
    }
    for format in ["--json", "--ndjson"] {
        let output = fixture.mode("--triage", REPO, "1", &[format]);
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["meta"]["requests"], 0);
        assert_eq!(report["data"]["counts"], json!({"awaiting_assignment": 5}));
        let rows = report["data"]["issues"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        for (row, title) in rows.iter().zip(titles.iter().chain([&Value::Null])) {
            assert_eq!(row.get("title"), Some(title), "{row}");
        }
    }
    let human = fixture.mode("--triage", REPO, "1", &[]);
    assert!(human.status.success(), "{human:?}");
    let text = String::from_utf8(human.stdout)?;
    assert!(!text.contains('\u{1b}'), "{text:?}");
    let headings: Vec<_> = text
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| line.split(" · applications ").next().unwrap())
        .collect();
    // 80 characters in all, counting the 23 before the repeated one and the ellipsis.
    let short = format!("Añadir paginación [31m {}…", "界".repeat(56));
    assert_eq!(short.chars().count(), 80);
    assert_eq!(
        headings,
        [
            "#1  Fix the export button · awaiting_assignment",
            "#2  awaiting_assignment",
            "#3  awaiting_assignment",
            &format!("#4  {short} · awaiting_assignment"),
            "#5  awaiting_assignment",
        ],
        "{text}"
    );
    Ok(())
}

/// An open, unassigned issue without pull requests, as triage reads it.
fn triage_node(applications: &[&str]) -> Value {
    let mut node = history(vec![], applications);
    node["state"] = json!("OPEN");
    node["assignees"] = json!({"nodes":[]});
    node["closedByPullRequestsReferences"] = json!({"nodes":[],"pageInfo":{"hasNextPage":false}});
    node["links"] = json!({"nodes":[],"pageInfo":{"hasPreviousPage":false}});
    node
}

fn history(events: Vec<Value>, applications: &[&str]) -> Value {
    let comments: Vec<_> = applications
        .iter()
        .map(|at| {
            json!({
                "author": {"login": "applicant", "__typename": "User"},
                "body": "applicant has applied to work on this issue", "createdAt": at
            })
        })
        .collect();
    json!({
        "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": events},
        "comments": {"pageInfo": {"hasPreviousPage": false}, "nodes": comments}
    })
}

#[test]
fn includes_closed_issues_and_scopes_events_and_waits_to_the_wave() -> Result<()> {
    let mut other = issue("other", 4, "open");
    other["repo"] = json!({"id": "other", "gitHubRepoFullName": "org/other"});
    let (fixture, store) = Fixture::seed(Some(vec![
        issue("first", 1, "closed"),
        issue("again", 1, "closed"),
        issue("second", 2, "open"),
        issue("third", 3, "open"),
        other,
    ]))?;
    let old = "2019-12-30T10:00:00Z";
    let start = "2020-01-01T00:00:00Z";
    let latest = "2020-01-03T10:00:00Z";
    let end = "2020-01-08T00:00:00Z";
    let first = history(
        vec![
            event("AssignedEvent", "alice", "2020-01-01T00:15:00Z"),
            event("UnassignedEvent", "alice", "2020-01-02T00:00:00Z"),
            event("AssignedEvent", "bob", latest),
        ],
        &[old, start, "2020-01-01T00:10:00Z"],
    );
    let second = history(vec![event("AssignedEvent", "alice", old)], &[]);
    let third = history(vec![event("AssignedEvent", "carol", end)], &[]);
    let now = Utc::now();
    cache_activity(&store, REPO, 1, &first, now - TimeDelta::minutes(1))?;
    cache_activity(&store, REPO, 2, &second, now)?;
    cache_activity(&store, REPO, 3, &third, now)?;
    let report = fixture.read("1", "--json");
    assert_eq!(report["meta"]["partial"], false, "{report}");
    let data = &report["data"];
    assert_eq!(data["repo"], REPO);
    assert_eq!(data["wave_number"], 1);
    assert_eq!(data["listed_issues"], 4);
    assert_eq!(data["verified_issues"], 3);
    assert_eq!(data["observed_issues"], 3);
    assert_eq!(data["complete_issues"], 3);
    assert_eq!(data["cached_issues"], 3);
    assert_eq!(data["assigned_issues"], 1);
    assert_eq!(data["unassigned_issues"], 1);
    assert_eq!(data["reassigned_issues"], 1);
    assert_eq!(data["carryover_issues"], 1);
    assert_eq!(data["last_assignment_at"], latest);
    assert_eq!(data["timing_samples"], 1);
    assert_eq!(data["median_seconds"], 900.0);
    assert!(data["listing_as_of"].is_string());
    assert!(
        data["oldest_observation_at"].as_str().unwrap() < data["observed_at"].as_str().unwrap()
    );
    assert_eq!(fixture.read("1", "--ndjson"), report);
    let current = fixture.read("current", "--json");
    assert_eq!(current["data"]["wave_number"], 2);
    assert_eq!(current["data"]["assigned_issues"], 0);
    assert!(current["data"]["last_assignment_at"].is_null());
    assert!(current["data"]["median_seconds"].is_null());
    let human = fixture.run(REPO, "1", &[]);
    let text = String::from_utf8(human.stdout)?;
    assert!(
        text.contains(REPO) && text.contains("15.0 min") && text.contains(latest),
        "{text}"
    );
    Ok(())
}

#[test]
fn incomplete_evidence_is_explicit_and_never_times_a_truncated_history() -> Result<()> {
    let (fixture, store) = Fixture::seed(Some(vec![
        issue("missing", 1, "open"),
        issue("truncated", 2, "closed"),
        issue("invalid", 0, "open"),
        issue("oversized", i32::MAX as u64 + 1, "open"),
    ]))?;
    let mut node = history(
        vec![event("AssignedEvent", "alice", "2020-01-01T01:00:00Z")],
        &["2020-01-01T00:30:00Z"],
    );
    node["comments"]["pageInfo"]["hasPreviousPage"] = json!(true);
    cache_activity(&store, REPO, 2, &node, Utc::now())?;
    let report = fixture.read("1", "--json");
    assert_eq!(report["meta"]["partial"], true, "{report}");
    assert!(!report["meta"]["warnings"].as_array().unwrap().is_empty());
    let data = &report["data"];
    assert_eq!(data["skipped_issues"], 2);
    assert_eq!(data["verified_issues"], 2);
    assert_eq!(data["observed_issues"], 1);
    assert_eq!(data["complete_issues"], 0);
    assert_eq!(data["timing_samples"], 0);
    assert!(data["median_seconds"].is_null());
    Ok(())
}

#[test]
fn an_in_ttl_listing_from_before_wave_end_cannot_establish_complete_coverage() -> Result<()> {
    let (fixture, store) = Fixture::seed(Some(vec![issue("first", 1, "closed")]))?;
    cache_activity(&store, REPO, 1, &history(vec![], &[]), Utc::now())?;
    let report = fixture.read("5", "--json");
    assert_eq!(report["data"]["complete_issues"], 1, "{report}");
    assert_eq!(report["meta"]["partial"], true, "{report}");
    assert!(
        report["meta"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .any(|warning| warning.contains("listing predates the end")
                && warning.contains("--fresh"))
    );
    Ok(())
}

#[test]
fn missing_scope_is_not_a_complete_empty_result_and_invalid_inputs_fail() -> Result<()> {
    let (fixture, _) = Fixture::seed(None)?;
    let report = fixture.read("current", "--json");
    assert_eq!(report["meta"]["partial"], true);
    assert!(report["data"]["listing_as_of"].is_null());
    assert!(report["data"]["observed_at"].is_null());
    let human = fixture.run(REPO, "current", &[]);
    let text = String::from_utf8(human.stdout)?;
    assert!(
        text.contains("Activity unknown") && !text.contains("0 distinct issues assigned"),
        "{text}"
    );
    for (repo, wave, code) in [
        ("invalid", "1", 2),
        ("org/..", "1", 2),
        (REPO, "3", 2),
        (REPO, "4", 1),
    ] {
        let output = fixture.run(repo, wave, &["--json"]);
        assert_eq!(output.status.code(), Some(code), "{output:?}");
    }
    Ok(())
}
