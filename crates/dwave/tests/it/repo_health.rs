//! `dwave repos --health` and `--sort merge-speed` against a seeded cache:
//! the catalogue comes from a fake Wave source and each repository's health
//! from a faked GitHub GraphQL `repository` node, so no test makes a request.

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::{
    engine::{Engine, EngineConfig, Freshness, RepoOptions},
    health::{cache_health, RepoHealth},
    source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    store::Store,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "repo_health-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    /// No GitHub token and no `gh` to ask for one.
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.root)
            .env("DWAVE_CONFIG", self.root.join("config.toml"))
            .env("DWAVE_DB", self.root.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn store(&self) -> Store {
        Store::open(self.root.join("cache.db")).unwrap()
    }
}

fn json_output(out: &Output, code: i32) -> Value {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let output: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(output["schema"], "dwave/v1");
    assert_eq!(output["meta"]["requests"], 0, "{output}");
    output
}

fn has_warning(output: &Value, text: &str) -> bool {
    output["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == text)
}

fn names(output: &Value) -> Vec<&str> {
    output["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["repo"]["gitHubRepoFullName"].as_str().unwrap())
        .collect()
}

struct Source;

impl WaveSource for Source {
    fn program(&self, slug: &str) -> anyhow::Result<Program> {
        Ok(json!({ "id": "stellar-id", "slug": slug }))
    }

    fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
        anyhow::bail!("fixture has no waves endpoint")
    }

    fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> anyhow::Result<Page<Issue>> {
        anyhow::bail!("fixture has no issue listing")
    }

    fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
        anyhow::bail!("fixture has no single-issue endpoint")
    }

    fn program_repos(&self, _: &str, _: &RepoQuery) -> anyhow::Result<Page<Value>> {
        let record = |name: &str, issues: u64| {
            json!({
                "id": format!("program-repo-{name}"),
                "issueCount": issues,
                "repo": { "id": format!("{name}-id"), "gitHubRepoFullName": name },
            })
        };
        Ok(Page {
            data: vec![
                record("org/alpha", 40),
                record("org/beta", 30),
                record("org/gamma", 20),
                record("org/delta", 10),
            ],
            total: Some(4),
            next_cursor: None,
        })
    }
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A GitHub GraphQL `repository` node whose merged pull requests took
/// `hours` each, by `authors` distinct people, the last a day ago.
fn graphql_node(now: DateTime<Utc>, language: &str, hours: i64, authors: usize) -> Value {
    let merged: Vec<Value> = (0..authors)
        .map(|index| {
            let merged_at = now - TimeDelta::days(1 + index as i64);
            json!({
                "createdAt": stamp(merged_at - TimeDelta::hours(hours)),
                "mergedAt": stamp(merged_at),
                "updatedAt": stamp(merged_at),
                "author": { "__typename": "User", "login": format!("contributor{index}") },
            })
        })
        .collect();
    json!({
        "nameWithOwner": "org/x",
        "primaryLanguage": { "name": language },
        "isArchived": false,
        "owner": { "login": "org" },
        "merged": { "nodes": merged },
        "closed": { "nodes": [{ "closedAt": stamp(now - TimeDelta::days(2)), "updatedAt": stamp(now) }] },
        "open": { "totalCount": 4 },
    })
}

/// A cached catalogue of four repositories, three of them with health.
fn seeded(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    let store = {
        let mut store = fixture.store();
        Engine::new(&mut store, &Source, EngineConfig::default())
            .ranked_repos(
                "stellar",
                &RepoOptions {
                    freshness: Freshness::Fresh,
                    ..RepoOptions::default()
                },
            )
            .unwrap();
        store
    };
    let now = Utc::now();
    for (repo, language, hours, authors) in [
        ("org/alpha", "TypeScript", 60, 9),
        ("org/beta", "Rust", 2, 8),
        ("org/gamma", "Go", 5, 3),
    ] {
        let health = RepoHealth::from_node(&graphql_node(now, language, hours, authors), now)
            .expect("a complete node");
        cache_health(&store, repo, Some(&health), now).unwrap();
    }
    fixture
}

#[test]
fn health_annotates_the_listed_page_from_the_cache() {
    let fixture = seeded("repo-health-page");
    let output = json_output(
        &fixture.run(&["repos", "--health", "--offline", "--json"]),
        0,
    );
    // The usual order and page: health only annotates it.
    assert_eq!(
        names(&output),
        ["org/alpha", "org/beta", "org/gamma", "org/delta"]
    );
    let beta = &output["data"][1]["dwave_health"];
    assert_eq!(beta["merged_prs"], 8);
    assert_eq!(beta["merged_prs_capped"], false);
    assert_eq!(beta["median_merge_hours"], 2.0);
    assert_eq!(beta["p75_merge_hours"], 2.0);
    assert_eq!(beta["outside_authors"], 8);
    assert_eq!(beta["closed_unmerged_prs"], 1);
    assert_eq!(beta["closed_unmerged_share"], 0.111);
    assert_eq!(beta["open_prs"], 4);
    assert_eq!(beta["primary_language"], "Rust");
    assert_eq!(beta["window_days"], 30);
    assert_eq!(beta["healthy"], true);
    assert!(beta["as_of"].is_string() && beta["last_merged_at"].is_string());
    // 60 hours is too slow outside Rust and Go; 3 authors are too few.
    assert_eq!(output["data"][0]["dwave_health"]["healthy"], false);
    assert_eq!(output["data"][2]["dwave_health"]["healthy"], false);
    // Never fetched: unknown, and the result says so.
    assert!(output["data"][3]["dwave_health"].is_null());
    // The existing field is still there.
    assert!(output["data"][3].get("dwave_available").is_some());
    assert_eq!(output["meta"]["partial"], true);
    assert!(has_warning(
        &output,
        "no cached health for 1 repositories in offline mode"
    ));
    assert_eq!(
        output["meta"]["health_check"],
        json!({
            "repos": 4, "cached": 3, "fetched": 0, "stale": 0, "unavailable": 1,
            "requests": 0, "batch_size": 20, "authenticated": null,
        })
    );

    // Online without a token: a warning, and still no request.
    let output = json_output(&fixture.run(&["repos", "--health", "--json"]), 0);
    assert_eq!(output["meta"]["health_check"]["authenticated"], false);
    assert!(output["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning
            .as_str()
            .unwrap()
            .starts_with("repository health needs a GitHub token")));
}

#[test]
fn merge_speed_ranks_a_bounded_candidate_set_then_pages_it() {
    let fixture = seeded("repo-health-sort");
    // Every repository is a candidate by default (up to 30).
    let output = json_output(
        &fixture.run(&["repos", "--sort", "merge-speed", "--offline", "--json"]),
        0,
    );
    assert_eq!(
        names(&output),
        ["org/beta", "org/gamma", "org/alpha", "org/delta"]
    );
    assert_eq!(output["page"]["total"], 4);
    assert_eq!(
        output["meta"]["health_check"]["candidates"],
        json!({ "order": "issues", "limit": 30, "ranked": 4, "matching": 4 })
    );

    let output = json_output(
        &fixture.run(&[
            "repos",
            "--sort",
            "merge-speed",
            "--offline",
            "--json",
            "--limit",
            "2",
            "--page",
            "2",
        ]),
        0,
    );
    assert_eq!(names(&output), ["org/alpha", "org/delta"]);
    assert_eq!(output["page"]["next_page"], Value::Null);

    // A page past the end says so, as the plain table does.
    let human = fixture.run(&[
        "repos",
        "--sort",
        "merge-speed",
        "--offline",
        "--limit",
        "2",
        "--page",
        "5",
    ]);
    assert_eq!(human.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("No repositories on page 5 of 2"),
        "{stdout}"
    );
    assert!(!stdout.contains("No matching repositories"), "{stdout}");

    // Three candidates by open issues leave out the fourth, and say so.
    let output = json_output(
        &fixture.run(&[
            "repos",
            "--sort",
            "merge-speed",
            "--candidates",
            "3",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(names(&output), ["org/beta", "org/gamma", "org/alpha"]);
    assert_eq!(output["meta"]["partial"], false);
    assert_eq!(output["page"]["total"], 3);
    assert_eq!(
        output["meta"]["health_check"]["candidates"],
        json!({ "order": "issues", "limit": 3, "ranked": 3, "matching": 4 })
    );
    assert!(has_warning(
        &output,
        "merge-speed ranked only the first 3 of 4 matching repositories in issues order; narrow with --search or --language, or raise --candidates (up to 100, 1 GitHub request per 20 uncached repositories)"
    ));

    // Candidates by stars (none recorded): ties fall back to issue count.
    let output = json_output(
        &fixture.run(&[
            "repos",
            "--sort",
            "merge-speed",
            "--candidates",
            "2",
            "--candidates-by",
            "stars",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(names(&output), ["org/beta", "org/alpha"]);
    assert_eq!(
        output["meta"]["health_check"]["candidates"]["order"],
        "stars"
    );

    let human = fixture.run(&["repos", "--sort", "merge-speed", "--offline"]);
    assert_eq!(human.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(
        lines[0]
            .contains(" MERGED 30D  MEDIAN     P75 AUTHORS CLOSED OPEN PRS LAST MERGE  HEALTHY"),
        "{stdout}"
    );
    assert_eq!(
        lines[1].split_whitespace().collect::<Vec<_>>(),
        ["org/beta", "30", "-", "8", "2.0h", "2.0h", "8", "11%", "4", "1d", "ago", "yes"]
    );
    assert_eq!(
        lines[3].split_whitespace().take(6).collect::<Vec<_>>(),
        ["org/alpha", "40", "-", "9", "2.5d", "2.5d"]
    );
    assert_eq!(
        lines[4].split_whitespace().collect::<Vec<_>>(),
        [
            "org/delta",
            "10",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-",
            "-"
        ]
    );
    assert!(stdout.contains(
        "Merge speed: ranked 4 of 4 matching repositories, taken in issues order (--candidates 30)"
    ));
    assert!(stdout.contains(
        "Health (GitHub, last 30 days): 3 of 4 repositories known (3 cached, 0 fetched, 0 stale) · 0 GitHub requests, 20 repositories per request"
    ));
}

#[test]
fn candidate_flags_need_merge_speed_and_health_ttl_is_configurable() {
    let fixture = Fixture::new("repo-health-usage");
    for args in [
        &["repos", "--candidates", "5"][..],
        &["repos", "--health", "--candidates-by", "stars"],
        &[
            "repos",
            "--sort",
            "merge-speed",
            "--candidates-by",
            "merge-speed",
        ],
        &["repos", "--sort", "merge-speed", "--candidates", "0"],
        &["repos", "--sort", "merge-speed", "--candidates", "101"],
    ] {
        let mut args = args.to_vec();
        args.push("--offline");
        assert_eq!(fixture.run(&args).status.code(), Some(2), "{args:?}");
    }
    // Help offers --candidates-by only the sorts it accepts.
    let help = fixture.run(&["repos", "--help"]);
    let stdout = String::from_utf8_lossy(&help.stdout);
    let candidates_by = stdout
        .split("--candidates-by <SORT>")
        .nth(1)
        .and_then(|rest| rest.split("\n\n      --").next())
        .unwrap_or_default();
    assert!(
        candidates_by.contains("[possible values: issues, stars, forks, available, weighted]"),
        "{stdout}"
    );
    assert!(!candidates_by.contains("- merge-speed"), "{stdout}");

    let get = |key: &str| {
        let output = json_output(&fixture.run(&["config", "get", key, "--json"]), 0);
        output["data"]["value"].clone()
    };
    assert_eq!(get("health_ttl"), "12h");
    let set = fixture.run(&["config", "set", "health_ttl", "soon"]);
    assert_eq!(set.status.code(), Some(2));
    assert_eq!(
        fixture
            .run(&["config", "set", "health_ttl", "2d"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(get("health_ttl"), "2d");
}
