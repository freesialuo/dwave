use chrono::Utc;
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::store::Store;

const ISSUE_ID: &str = "a4771015-3300-426d-a6e1-608ac2cab9f3";
const MISSING_ID: &str = "b5771015-3300-426d-a6e1-608ac2cab9f3";

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        // Cargo retains the small SQLite and TOML fixtures inside its target directory.
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("cli-{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dwave"));
        command
            .current_dir(&self.root)
            .env("DWAVE_CONFIG", self.root.join("config.toml"))
            .env("DWAVE_DB", self.root.join("cache.db"))
            // No test reads the machine's GitHub credentials: the tool finds
            // no token in the environment and no `gh` to ask for one. A
            // test that wants a token sets GITHUB_TOKEN itself.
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

    fn write_issue(&self, pending: u32) {
        self.store()
            .upsert_issue(
                &json!({
                    "id": ISSUE_ID,
                    "waveProgramId": "stellar-id",
                    "title": "Improve documentation",
                    "state": "open",
                    "pendingApplicationsCount": pending,
                    "points": 500,
                    "prLink": null,
                    "assignedApplicant": null,
                    "gitHubIssueNumber": 77,
                    "repo": { "gitHubRepoFullName": "org/project" },
                    "extraField": "preserved"
                }),
                Utc::now(),
            )
            .unwrap();
    }
}

fn assert_status(out: &Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn envelope(out: &Output, code: i32) -> Value {
    assert_status(out, code);
    let output: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(output["schema"], "dwave/v1");
    assert_eq!(output["meta"]["requests"], 0);
    assert!(output["meta"]["partial"].is_boolean());
    assert!(output["meta"]["warnings"].is_array());
    output
}

#[test]
fn a_budget_limited_sync_never_reports_an_exact_total() {
    use wave_core::{
        engine::{Engine, EngineConfig, ListingOptions, RepoOptions},
        filter::Filter,
        source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    };

    struct Source;
    impl WaveSource for Source {
        fn program(&self, slug: &str) -> anyhow::Result<Program> {
            Ok(json!({ "id": "stellar-id", "slug": slug }))
        }

        fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
            anyhow::bail!("fixture has no waves endpoint")
        }

        // Wave counts 100 issues, but its pages keep going.
        fn issues_page(
            &self,
            _: &RemoteQuery,
            cursor: Option<&str>,
        ) -> anyhow::Result<Page<Issue>> {
            let at: u32 = cursor.map_or(0, |cursor| cursor.parse().unwrap());
            Ok(Page {
                data: vec![json!({
                    "id": format!("issue-{at}"), "state": "open", "title": "Open issue",
                    "waveProgramId": "stellar-id", "updatedAt": "2026-02-20T00:00:00Z",
                    "points": 100, "prLink": null, "assignedApplicant": null,
                    "gitHubIssueNumber": at + 1,
                    "repo": {"gitHubRepoFullName": "org/project"},
                })],
                total: Some(100),
                next_cursor: Some((at + 1).to_string()),
            })
        }

        fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
            anyhow::bail!("fixture has no single-issue endpoint")
        }

        fn program_repos(&self, _: &str, query: &RepoQuery) -> anyhow::Result<Page<Value>> {
            Ok(Page {
                data: vec![json!({
                    "id": format!("program-repo-{}", query.page),
                    "issueCount": 1,
                    "repo": { "gitHubRepoFullName": format!("org/repo-{}", query.page) },
                })],
                total: Some(2),
                next_cursor: Some((query.page + 1).to_string()),
            })
        }
    }

    let fixture = Fixture::new("budget-limited-totals");
    {
        let mut store = fixture.store();
        // The program, the size probe, and one page: a prefix of the scope.
        let tight = EngineConfig {
            max_requests: 3,
            ..EngineConfig::default()
        };
        let all = ListingOptions {
            all: true,
            ..ListingOptions::default()
        };
        let listing = Engine::new(&mut store, &Source, tight)
            .list("stellar", &Filter::default(), all)
            .unwrap();
        assert!(listing.partial);
        assert!(!listing.total_exact);
        // Two catalogue pages, while Wave still advertises another.
        let tight = EngineConfig {
            max_requests: 2,
            ..EngineConfig::default()
        };
        let repos = Engine::new(&mut store, &Source, tight)
            .ranked_repos("stellar", &RepoOptions::default())
            .unwrap();
        assert!(repos.partial && !repos.total_exact);
    }
    for args in [
        &["issues"][..],
        &["issues", "--all"],
        &["issues", "--group-by", "repo"],
        &["repos"],
    ] {
        let mut json_args = args.to_vec();
        json_args.extend(["--offline", "--json"]);
        let output = envelope(&fixture.run(&json_args), 0);
        assert_eq!(output["meta"]["partial"], true, "{args:?}");
        assert_eq!(output["page"]["total_exact"], false, "{args:?}");
    }
    let human = |args: &[&str]| {
        let mut args = args.to_vec();
        args.push("--offline");
        let output = fixture.run(&args);
        assert_status(&output, 0);
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    // Only a prefix of the scope was read: the count is no confirmed total,
    // and the footer does not call it one.
    const INEXACT: &str = " (listing incomplete)";
    let all = human(&["issues", "--all"]);
    let footer = all.lines().last().unwrap();
    assert!(
        footer.starts_with("Page 1 · ") && footer.ends_with(&format!(" issue(s){INEXACT}")),
        "{all}"
    );
    let grouped = human(&["issues", "--group-by", "repo"]);
    assert!(
        grouped.contains(&format!(" issues{INEXACT} · ")),
        "{grouped}"
    );
    assert!(!all.contains("confirmed") && !grouped.contains("confirmed"));
    let repos = human(&["repos"]);
    assert_eq!(
        repos.lines().last(),
        Some("Page 1 · 2 of 2 repositories listed so far · use one with: dwave issues --repo OWNER/REPO"),
        "{repos}"
    );

    // A passthrough page can still report Wave's 100 when only the first
    // issue has been read. This is not a count of confirmed matches.
    let passthrough = Fixture::new("budget-limited-passthrough");
    let tight = EngineConfig {
        max_requests: 2,
        ..EngineConfig::default()
    };
    let listing = Engine::new(&mut passthrough.store(), &Source, tight)
        .list("stellar", &Filter::default(), ListingOptions::default())
        .unwrap();
    assert_eq!((listing.data.len(), listing.total), (1, 100));
    assert!(!listing.total_exact);
    let output = passthrough.run(&["issues", "--offline"]);
    assert_status(&output, 0);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).lines().last(),
        Some("Page 1 · 1 of 100 issue(s) (Wave total, listing incomplete) · next: --page 2"),
    );
}

#[test]
fn offline_search_without_cached_rows_reports_a_lower_bound() {
    let fixture = Fixture::new("uncached-title-search");
    let args = ["issues", "--offline", "--search", "XDR", "--limit", "1"];
    let mut machine = args.to_vec();
    machine.push("--json");
    let result = envelope(&fixture.run(&machine), 0);
    assert_eq!(result["meta"]["partial"], true);
    assert_eq!(result["page"]["total_exact"], false);
    assert_eq!(result["page"]["total"], 0);
    assert_eq!(result["page"]["next_page"], Value::Null);

    let human = fixture.run(&args);
    assert_status(&human, 0);
    assert!(String::from_utf8(human.stdout)
        .unwrap()
        .contains("0 issue(s) confirmed so far"));
}

#[test]
fn validates_filters_and_global_arguments_as_usage_errors() {
    let fixture = Fixture::new("invalid-args");
    for args in [
        &["issues", "--fresh", "--offline"][..],
        &["sync", "--offline", "--full"],
        &["issue", "show", "invalid", "--offline"],
        &["issues", "--json", "--ndjson"],
        &["waves", "--current", "--next"],
        &["waves", "--current", "--number", "12"],
        &["waves", "--next", "--number", "12"],
        &["waves", "--number", "0"],
        &["waves", "--number", "abc"],
        &["issues", "--offline", "--limit", "0"],
        &["issues", "--pending", "8..=3"],
        &["issues", "--has-pr", "--no-pr"],
        &["issues", "--min-points", "100", "--max-points", "60"],
        &["issues", "--preset", "repo", "--explain"],
        &["config", "set", "max_requests", "0"],
        &["config", "set", "wave_rate", "1e-100"],
    ] {
        let out = fixture.run(args);
        assert_status(&out, 2);
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
    }
}

#[test]
fn config_set_can_repair_a_previously_accepted_invalid_rate() {
    let fixture = Fixture::new("legacy-rate");
    fs::write(fixture.root.join("config.toml"), "wave_rate = 1e-100\n").unwrap();
    let repaired = envelope(
        &fixture.run(&["config", "set", "wave_rate", "2.0", "--json"]),
        0,
    );
    assert_eq!(repaired["data"]["value"], 2.0);
    let stored = envelope(&fixture.run(&["config", "get", "wave_rate", "--json"]), 0);
    assert_eq!(stored["data"], repaired["data"]);
}

#[test]
fn persists_defaults_and_presets_and_applies_explicit_overrides() {
    let fixture = Fixture::new("config-presets");
    let rate = envelope(&fixture.run(&["--json", "config", "get", "wave_rate"]), 0);
    assert_eq!(rate["data"]["value"], 2.0);
    let set_rate = envelope(
        &fixture.run(&["config", "set", "wave_rate", "3.5", "--json"]),
        0,
    );
    assert_eq!(set_rate["data"]["value"], 3.5);
    let program = envelope(&fixture.run(&["program", "use", "other-wave", "--json"]), 0);
    assert_eq!(program["meta"]["program"], "other-wave");
    let threshold = envelope(
        &fixture.run(&["config", "set", "high_value_min_points", "250", "--json"]),
        0,
    );
    assert_eq!(threshold["data"]["value"], 250);
    let save = envelope(
        &fixture.run(&[
            "preset",
            "save",
            "triage",
            "--state",
            "all",
            "--pending",
            "..=2",
            "--no-pr",
            "--repo",
            "org/project",
            "--json",
        ]),
        0,
    );
    assert!(save["data"][0]["filter"]["state"].is_null());
    let list = envelope(&fixture.run(&["preset", "list", "--json"]), 0);
    let presets = list["data"].as_array().unwrap();
    let get = |name| {
        presets
            .iter()
            .find(|preset| preset["name"] == name)
            .unwrap()
    };
    assert_eq!(get("high-value")["filter"]["points"]["min"], 250);
    assert_eq!(get("triage")["filter"]["pending"]["max"], 2);
    assert!(get("triage")["filter"]["state"].is_null());

    let plan = envelope(
        &fixture.run(&[
            "issues",
            "--preset",
            "triage",
            "--state",
            "open",
            "--has-pr",
            "--explain",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(plan["meta"]["program"], "other-wave");
    assert_eq!(plan["data"]["mode"], "scoped_sync");
    assert_eq!(plan["data"]["remote"]["state"], "open");
    assert_eq!(plan["data"]["remote"]["has_pr"], true);
    assert_eq!(plan["data"]["local"]["pending"]["max"], 2);
    assert_eq!(plan["data"]["local"]["repos"][0], "org/project");
    let high_value = envelope(
        &fixture.run(&[
            "issues",
            "--preset",
            "high-value",
            "--explain",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(high_value["data"]["local"]["points"]["min"], 250);
    assert_eq!(high_value["data"]["local"]["assigned"], false);
    let overridden = envelope(
        &fixture.run(&[
            "issues",
            "--preset",
            "high-value",
            "--min-points",
            "150",
            "--explain",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(overridden["data"]["local"]["points"]["min"], 150);
    let default_plan = envelope(
        &fixture.run(&["issues", "--program", "stellar", "--explain", "--json"]),
        0,
    );
    assert_eq!(default_plan["meta"]["program"], "stellar");
    assert_eq!(default_plan["data"]["mode"], "passthrough");

    assert_status(&fixture.run(&["preset", "rm", "untouched"]), 0);
    assert_status(
        &fixture.run(&["issues", "--preset", "untouched", "--explain"]),
        2,
    );
    let alternate = envelope(
        &fixture.run(&[
            "--config",
            "another.toml",
            "config",
            "get",
            "default_program",
            "--json",
        ]),
        0,
    );
    assert_eq!(alternate["data"]["value"], "stellar");
}

#[test]
fn emits_one_ndjson_envelope_per_preset() {
    let fixture = Fixture::new("ndjson");
    let output = fixture.run(&["preset", "list", "--ndjson"]);
    assert_status(&output, 0);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let records: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 5);
    for record in records {
        assert_eq!(record["schema"], "dwave/v1");
        assert_eq!(record["meta"]["requests"], 0);
        assert_eq!(record["data"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn shortlist_watch_references_survive_disappearance_and_leave_json_unchanged() {
    let fixture = Fixture::new("watch-refs");
    fixture.write_issue(0);
    let human = |args: &[&str], code| {
        let out = fixture
            .command()
            .args(args)
            .args(["--offline", "-v"])
            .output()
            .unwrap();
        assert_status(&out, code);
        assert!(String::from_utf8_lossy(&out.stderr).contains("Requests: 0"));
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("org/project#77") && text.contains(ISSUE_ID),
            "{text}"
        );
        text
    };
    human(&["watch", "add", ISSUE_ID, "--note", "shortlist"], 0);
    fixture
        .store()
        .watch_add(MISSING_ID, None, Utc::now())
        .unwrap();
    let list = human(&["watch", "list"], 0);
    assert!(list.contains("shortlist") && list.contains(MISSING_ID));
    let json = envelope(&fixture.run(&["watch", "list", "--offline", "--json"]), 0);
    assert_eq!(json["data"][0]["issue_id"], ISSUE_ID);
    assert_eq!(json["data"][0].as_object().unwrap().len(), 3);
    fixture.store().watch_remove(MISSING_ID).unwrap();
    envelope(&fixture.run(&["watch", "check", "--offline", "--json"]), 0);
    fixture
        .store()
        .set_issue_missing(ISSUE_ID, Utc::now())
        .unwrap();
    assert!(human(&["watch", "check"], 10).contains("disappeared"));
    let history = human(&["watch", "log"], 0);
    assert!(history
        .lines()
        .filter(|line| line.contains(ISSUE_ID))
        .all(|line| line.contains("org/project#77")));
    human(&["watch", "rm", ISSUE_ID], 0);
}

#[test]
fn shortlist_issue_details_share_ranking_math_and_preserve_body_lines_on_request() {
    let fixture = Fixture::new("shortlist-details");
    let issue = json!({
        "id": ISSUE_ID, "title": "Docs", "points": 12.5, "pointsMultiplier": 3,
        "labels": [{"name": "good first issue"}, "Rust", {"name": "\u{1b}[31mtest"}],
        "body": "First line\r\n\n  Run \u{1b}[31mtests"
    });
    fixture.store().upsert_issue(&issue, Utc::now()).unwrap();
    let args = ["issue", "show", ISSUE_ID, "--offline"];
    let out = fixture.run(&args);
    assert_status(&out, 0);
    let summary = String::from_utf8(out.stdout).unwrap();
    assert!(summary.contains("Weighted points: 38 (3x)"), "{summary}");
    assert!(summary.contains("Labels: good first issue, Rust,  [31mtest"));
    assert!(!summary.contains("First line") && !summary.contains('\u{1b}'));
    let out = fixture.command().args(args).arg("--body").output().unwrap();
    assert_status(&out, 0);
    let full = String::from_utf8(out.stdout).unwrap();
    assert!(full.contains("First line\n\n  Run  [31mtests\n") && !full.contains('\u{1b}'));
    let json = envelope(
        &fixture
            .command()
            .args(args)
            .args(["--body", "--json"])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(json["data"], issue);
}

#[test]
fn watch_reports_confirmed_changes_and_partial_errors_with_json() {
    let fixture = Fixture::new("watch");
    fixture.write_issue(0);
    let issue = envelope(
        &fixture.run(&["issue", "show", ISSUE_ID, "--offline", "--json"]),
        0,
    );
    assert_eq!(issue["data"]["extraField"], "preserved");
    assert_eq!(issue["data"]["pendingApplicationsCount"], 0);
    let add = envelope(
        &fixture.run(&[
            "watch",
            "add",
            ISSUE_ID,
            "--note",
            "Follow up",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(add["data"][0]["note"], "Follow up");
    let baseline = envelope(&fixture.run(&["watch", "check", "--offline", "--json"]), 0);
    assert_eq!(baseline["data"], json!([]));
    assert_eq!(baseline["meta"]["partial"], false);

    fixture
        .store()
        .watch_add(MISSING_ID, None, Utc::now())
        .unwrap();
    fixture.write_issue(1);
    let changed = envelope(&fixture.run(&["watch", "check", "--offline", "--json"]), 10);
    assert_eq!(changed["meta"]["partial"], true);
    assert_eq!(changed["data"][0]["issue_id"], ISSUE_ID);
    assert_eq!(changed["data"][0]["type"], "applications_changed");
    assert_eq!(changed["data"][0]["from"], 0);
    assert_eq!(changed["data"][0]["to"], 1);

    let incomplete = envelope(&fixture.run(&["watch", "check", "--offline", "--json"]), 1);
    assert_eq!(incomplete["data"], json!([]));
    assert_eq!(incomplete["meta"]["partial"], true);
    assert!(incomplete["meta"]["warnings"][0]
        .as_str()
        .unwrap()
        .contains(MISSING_ID));

    let history = envelope(&fixture.run(&["watch", "log", ISSUE_ID, "--json"]), 0);
    assert_eq!(
        history["data"][0]["changes"][0]["type"],
        "applications_changed"
    );
    let remove = envelope(
        &fixture.run(&["watch", "rm", MISSING_ID, "--offline", "--json"]),
        0,
    );
    assert_eq!(remove["data"][0]["removed"], true);
}

#[test]
fn issue_show_keeps_wave_data_when_github_identity_is_invalid() {
    let fixture = Fixture::new("invalid-github-identity");
    fixture
        .store()
        .upsert_issue(
            &json!({
                "id": ISSUE_ID,
                "title": "Wave issue with malformed repository metadata",
                "gitHubIssueNumber": 77,
                "repo": { "gitHubRepoFullName": "not an owner/repo" }
            }),
            Utc::now(),
        )
        .unwrap();

    let issue = envelope(
        &fixture.run(&["issue", "show", ISSUE_ID, "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(issue["data"]["id"], ISSUE_ID);
    assert_eq!(issue["meta"]["partial"], true);
    assert!(issue["data"]["github"].is_null());
    // Nothing GitHub could be asked about, rather than a check that failed.
    assert_eq!(issue["data"]["github_missing"], true);
    assert!(issue["meta"]["warnings"][0]
        .as_str()
        .unwrap()
        .contains("GitHub"));
}

/// A GitHub status as a check would have cached it just now.
fn seed_github(
    fixture: &Fixture,
    repo: &str,
    number: u64,
    status: &wave_core::github::GhIssueStatus,
) {
    wave_core::github::cache_status(&fixture.store(), repo, number, Some(status), Utc::now())
        .unwrap();
}

/// What a check without a token finds for an issue of `repo` that an open
/// pull request of another repository cross-references: it may close the
/// issue or only mention it, and GitHub's REST API does not say which.
fn unsettled(repo: &str) -> wave_core::github::GhIssueStatus {
    let outside =
        wave_core::github::GhPr::new("https://github.com/else/where/pull/7", "open", false, None);
    wave_core::github::GhIssueStatus::new(repo, "open", [], [outside])
}

fn closing_pr(repo: &str, number: u64) -> wave_core::github::GhPr {
    let url = format!("https://github.com/{repo}/pull/{number}");
    wave_core::github::GhPr::new(url, "open", false, Some(true))
}

#[test]
fn issue_show_github_prints_readable_status_and_keeps_json_structured() {
    use wave_core::github::GhIssueStatus;

    let fixture = Fixture::new("issue-show-github");
    fixture.write_issue(0);
    let taken = GhIssueStatus::new("org/project", "open", [], [closing_pr("org/project", 91)]);
    seed_github(&fixture, "org/project", 77, &taken);

    let args = ["issue", "show", ISSUE_ID, "--github", "--offline"];
    let human = fixture.run(&args);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let github: Vec<_> = stdout
        .lines()
        .filter(|line| line.starts_with("GitHub") && !line.starts_with("GitHub issue:"))
        .collect();
    assert_eq!(
        github[..5],
        [
            "GitHub: taken: open PR #91",
            "GitHub state: open",
            "GitHub assignees: none",
            "GitHub PR: #91 open, closes this issue  https://github.com/org/project/pull/91",
            "GitHub disagrees with Wave: open PR on GitHub, no Wave PR link",
        ],
        "{stdout}"
    );
    assert!(github[5].starts_with("GitHub as of: 20"), "{stdout}");
    assert!(
        !stdout.contains("linked_prs") && !stdout.contains('{'),
        "{stdout}"
    );

    let mut machine = args.to_vec();
    machine.push("--json");
    let issue = envelope(&fixture.run(&machine), 0);
    assert_eq!(issue["meta"]["partial"], false);
    assert_eq!(
        issue["data"]["github"],
        json!({
            "state": "open", "assignees": [],
            "linked_prs": ["https://github.com/org/project/pull/91"],
            "prs": [{ "url": "https://github.com/org/project/pull/91", "state": "open",
                      "draft": false, "closes": true, "claims": true }],
            "available": false, "taken_by": "closing_pr",
        })
    );
    assert!(issue["data"]["github_as_of"].is_string());

    // What GitHub could not settle is shown as unknown, never as available.
    seed_github(&fixture, "org/project", 77, &unsettled("org/project"));
    let human = fixture.run(&args);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains(
            "\nGitHub: unknown: open PR else/where#7 may close this issue\n\
             GitHub state: open\n\
             GitHub assignees: none\n\
             GitHub PR: else/where#7 open  https://github.com/else/where/pull/7\n"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains("available"), "{stdout}");
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("Warning: GitHub does not say without a token whether open PR else/where#7 closes org/project#77"),
        "{stderr}"
    );
    let issue = envelope(&fixture.run(&machine), 0);
    assert_eq!(issue["meta"]["partial"], true);
    assert_eq!(issue["data"]["github"]["available"], Value::Null);
    assert_eq!(issue["data"]["github"]["taken_by"], Value::Null);
    assert_eq!(issue["data"]["github"]["prs"][0]["closes"], Value::Null);
}

#[test]
fn watch_shows_github_changes_in_words() {
    use wave_core::github::GhIssueStatus;

    let fixture = Fixture::new("watch-github");
    fixture.write_issue(0);
    assert_status(&fixture.run(&["watch", "add", ISSUE_ID, "--offline"]), 0);
    seed_github(
        &fixture,
        "org/project",
        77,
        &GhIssueStatus::new("org/project", "open", [], []),
    );
    let baseline = envelope(
        &fixture.run(&["watch", "check", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(baseline["data"], json!([]));

    let taken = GhIssueStatus::new("org/project", "open", [], [closing_pr("org/project", 91)]);
    seed_github(&fixture, "org/project", 77, &taken);
    let changed = fixture.run(&["watch", "check", "--github", "--offline"]);
    assert_status(&changed, 10);
    let words = "github changed  open; no assignee; no PR; available on GitHub → open; no assignee; PR org/project#91 open, closes this issue; taken: open PR org/project#91";
    let stdout = String::from_utf8_lossy(&changed.stdout);
    assert!(stdout.trim_end().ends_with(words), "{stdout}");

    let log = fixture.run(&["watch", "log", ISSUE_ID]);
    assert_status(&log, 0);
    let stdout = String::from_utf8_lossy(&log.stdout);
    assert!(stdout.contains(words), "{stdout}");
    assert!(
        stdout.contains(r#""github":"open; no assignee; no PR; available on GitHub""#),
        "{stdout}"
    );
    assert!(!stdout.contains("linked_prs"), "{stdout}");
    // Machines still get the structured status.
    let log = envelope(&fixture.run(&["watch", "log", ISSUE_ID, "--json"]), 0);
    assert_eq!(log["data"][0]["changes"][0]["type"], "github_changed");
    assert_eq!(log["data"][0]["changes"][0]["to"]["taken_by"], "closing_pr");
    assert_eq!(log["data"][0]["snapshot"]["github"]["available"], false);
}

#[test]
fn renders_offline_program_waves_and_issue_pages_from_the_shared_store() {
    use wave_core::{
        engine::{Engine, EngineConfig, Freshness, ListingOptions},
        filter::Filter,
        source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    };

    struct Source {
        count: usize,
    }
    impl WaveSource for Source {
        fn program(&self, slug: &str) -> anyhow::Result<Program> {
            Ok(json!({ "id": "stellar-id", "slug": slug }))
        }

        fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
            Ok(vec![
                json!({ "id": "wave-5", "waveNumber": 5, "status": "completed" }),
                json!({
                    "id": "wave-6", "waveNumber": 6, "status": "active",
                    "budgetUSD": "75000.00",
                }),
                json!({
                    "id": "wave-12", "waveNumber": 12, "status": "upcoming",
                    "startDate": "2999-12-16T14:00:35.145Z", "endDate": null,
                }),
            ])
        }

        fn issues_page(
            &self,
            query: &RemoteQuery,
            cursor: Option<&str>,
        ) -> anyhow::Result<Page<Issue>> {
            let issues = [
                json!({
                    "id": ISSUE_ID, "state": "open", "title": "First issue",
                    "waveProgramId": "stellar-id", "updatedAt": "2026-02-20T00:00:00Z",
                    "gitHubIssueNumber": 77, "repo": {"gitHubRepoFullName": "org/project"},
                }),
                json!({
                    "id": MISSING_ID, "state": "open", "title": "Second issue",
                    "waveProgramId": "stellar-id", "updatedAt": "2026-02-19T00:00:00Z",
                    "prLink": null, "assignedApplicant": null,
                }),
            ];
            let offset: usize = cursor.unwrap_or("0").parse()?;
            let data: Vec<_> = issues
                .into_iter()
                .take(self.count)
                .skip(offset)
                .take(query.limit as usize)
                .collect();
            let end = offset + data.len();
            Ok(Page {
                data,
                total: Some(self.count as u64),
                next_cursor: (end < self.count).then(|| end.to_string()),
            })
        }

        fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
            anyhow::bail!("fixture has no single-issue endpoint")
        }
    }

    let fixture = Fixture::new("listing");
    {
        let mut store = fixture.store();
        let mut engine = Engine::new(&mut store, &Source { count: 2 }, EngineConfig::default());
        engine
            .list(
                "stellar",
                &Filter::default(),
                ListingOptions {
                    limit: 1,
                    page: 2,
                    ..ListingOptions::default()
                },
            )
            .unwrap();
        engine.waves("stellar-id", Freshness::Fresh).unwrap();
    }

    let current = envelope(
        &fixture.run(&["waves", "--current", "--offline", "--json"]),
        0,
    );
    assert_eq!(current["data"].as_array().unwrap().len(), 1);
    assert_eq!(current["data"][0]["waveNumber"], 6);
    assert_eq!(current["data"][0]["budgetUSD"], "75000.00");

    let next = envelope(&fixture.run(&["waves", "--next", "--offline", "--json"]), 0);
    assert_eq!(
        next["data"],
        json!([{
            "id": "wave-12", "waveNumber": 12, "status": "upcoming",
            "startDate": "2999-12-16T14:00:35.145Z", "endDate": null,
        }])
    );
    let numbered = |number| {
        envelope(
            &fixture.run(&["waves", "--number", number, "--offline", "--ndjson"]),
            0,
        )
    };
    assert_eq!(numbered("12")["data"], next["data"]);
    assert_eq!(
        numbered("5")["data"],
        json!([{
            "id": "wave-5", "waveNumber": 5, "status": "completed"
        }])
    );
    assert_eq!(numbered("1")["data"], json!([]));

    let waves = fixture.run(&["waves", "--offline"]);
    assert_status(&waves, 0);
    let stdout = String::from_utf8_lossy(&waves.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[0].contains(" BUDGET "), "{stdout}");
    let (footer, rows) = lines[1..].split_last().unwrap();
    assert!(footer.starts_with("Times are local (UTC"), "{stdout}");
    let budgets: Vec<_> = rows
        .iter()
        .map(|line| line.split_whitespace().nth(2).unwrap())
        .collect();
    assert_eq!(budgets, ["-", "$75,000", "-"], "{stdout}");

    let program = envelope(
        &fixture.run(&[
            "program",
            "show",
            "stellar",
            "--program",
            "ignore-me",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(program["data"]["id"], "stellar-id");
    assert_eq!(program["meta"]["program"], "stellar");

    let issue_page = envelope(
        &fixture.run(&[
            "issues",
            "--limit",
            "1",
            "--page",
            "2",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(
        issue_page["page"],
        json!({ "page": 2, "limit": 1, "total": 2, "pages": 2, "next_page": null })
    );
    assert_eq!(issue_page["data"][0]["title"], "Second issue");
    assert_eq!(issue_page["meta"]["partial"], false);

    let update_scope = |count| {
        let mut store = fixture.store();
        Engine::new(&mut store, &Source { count }, EngineConfig::default())
            .list(
                "stellar",
                &Filter::default(),
                ListingOptions {
                    full: true,
                    ..ListingOptions::default()
                },
            )
            .unwrap();
    };
    update_scope(1);
    let baseline = envelope(
        &fixture.run(&["issues", "--new-since-last", "--offline", "--json"]),
        0,
    );
    assert_eq!(baseline["data"], json!([]));
    assert_eq!(baseline["meta"]["partial"], false);
    let new_and_free = [
        "issues",
        "--unassigned",
        "--new-since-last",
        "--github",
        "--offline",
        "--json",
    ];
    assert_eq!(envelope(&fixture.run(&new_and_free), 0)["data"], json!([]));

    update_scope(2);
    let out_of_range = envelope(
        &fixture.run(&[
            "issues",
            "--new-since-last",
            "--page",
            "9",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(out_of_range["page"]["total"], 1);
    assert_eq!(out_of_range["data"], json!([]));

    let delivered = envelope(
        &fixture.run(&["issues", "--new-since-last", "--offline", "--json"]),
        10,
    );
    assert_eq!(delivered["data"][0]["title"], "Second issue");
    let repeat = envelope(
        &fixture.run(&["issues", "--new-since-last", "--offline", "--json"]),
        0,
    );
    assert_eq!(repeat["data"], json!([]));

    // A new issue whose Wave record names no GitHub issue can never be
    // confirmed: it is counted, left out, and not asked about again.
    let unlinked = envelope(&fixture.run(&new_and_free), 0);
    assert_eq!(unlinked["data"], json!([]));
    assert_eq!(unlinked["meta"]["partial"], false);
    assert_eq!(
        unlinked["meta"]["warnings"],
        json!([
            "1 new issue(s) not found on GitHub and left out, see the other warnings",
            "Wave issue has no GitHub repository or issue number",
        ])
    );
    assert_eq!(
        unlinked["meta"]["github_check"],
        json!({
            "filtered": true, "scope": "new", "issues": 1, "verified": 0, "taken": 0,
            "taken_by": { "closed": 0, "assignee": 0, "closing_pr": 0, "referencing_pr": 0 },
            "removed": 0, "missing": 1, "unverified": 0, "unchecked": 0,
            "drift": 0, "drift_by": { "assignee": 0, "pr": 0, "closed": 0, "applications": 0 },
        })
    );
    assert_eq!(unlinked["page"]["total"], 0);
    assert_eq!(unlinked["page"].get("total_exact"), None);
    // It is gone from the queue, with or without the check.
    for args in [
        &new_and_free[..],
        &[
            "issues",
            "--unassigned",
            "--new-since-last",
            "--offline",
            "--json",
        ],
    ] {
        let repeat = envelope(&fixture.run(args), 0);
        assert_eq!(repeat["data"], json!([]));
        assert_eq!(repeat["meta"].get("github_check"), None);
    }

    let reference = "org/project#77";
    envelope(
        &fixture.run(&["watch", "add", reference, "--offline", "--json"]),
        0,
    );
    envelope(&fixture.run(&["watch", "check", "--offline", "--json"]), 0);
    fixture
        .store()
        .set_issue_missing(ISSUE_ID, Utc::now())
        .unwrap();
    let gone = envelope(&fixture.run(&["watch", "check", "--offline", "--json"]), 10);
    assert_eq!(gone["data"][0]["type"], "disappeared");
    let log = envelope(
        &fixture.run(&[
            "watch",
            "log",
            "https://github.com/Org/Project/issues/77",
            "--json",
        ]),
        0,
    );
    assert_eq!(log["data"][0]["issue_id"], ISSUE_ID);
    assert_eq!(log["data"][0]["changes"][0]["type"], "disappeared");
    let removed = envelope(
        &fixture.run(&["watch", "rm", reference, "--offline", "--json"]),
        0,
    );
    assert_eq!(
        removed["data"],
        json!([{ "issue_id": ISSUE_ID, "removed": true }])
    );
}

#[test]
fn no_pr_listings_warn_that_wave_pr_status_lags_unless_github_checked() {
    use wave_core::{
        engine::{Engine, EngineConfig, ListingOptions},
        filter::Filter,
        github::{cache_status, GhIssueStatus},
        source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    };

    struct Source;
    impl WaveSource for Source {
        fn program(&self, slug: &str) -> anyhow::Result<Program> {
            Ok(json!({ "id": "stellar-id", "slug": slug }))
        }

        fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
            anyhow::bail!("fixture has no waves endpoint")
        }

        fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> anyhow::Result<Page<Issue>> {
            Ok(Page {
                data: vec![json!({
                    "id": ISSUE_ID, "state": "open", "title": "No PR yet",
                    "waveProgramId": "stellar-id", "updatedAt": "2026-02-20T00:00:00Z",
                    "prLink": null, "assignedApplicant": null, "gitHubIssueNumber": 77,
                    "repo": {"gitHubRepoFullName": "org/project"},
                })],
                total: Some(1),
                next_cursor: None,
            })
        }

        fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
            anyhow::bail!("fixture has no single-issue endpoint")
        }
    }

    const LAG: &str = "Wave PR status can lag behind GitHub; verify with --github before applying";
    let fixture = Fixture::new("no-pr-lag");
    {
        let mut store = fixture.store();
        for has_pr in [None, Some(false)] {
            Engine::new(&mut store, &Source, EngineConfig::default())
                .list(
                    "stellar",
                    &Filter {
                        has_pr,
                        ..Filter::default()
                    },
                    ListingOptions::default(),
                )
                .unwrap();
        }
        // With --github the row stays only while GitHub confirms it is free.
        let free = GhIssueStatus::new("org/project", "open", [], []);
        cache_status(&store, "org/project", 77, Some(&free), Utc::now()).unwrap();
    }
    let lag_warnings = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["--offline", "--json"]);
        let output = envelope(&fixture.run(&args), 0);
        assert_eq!(output["data"][0]["title"], "No PR yet");
        output["meta"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|warning| *warning == LAG)
            .count()
    };
    assert_eq!(lag_warnings(&["issues", "--no-pr"]), 1);
    assert_eq!(lag_warnings(&["issues", "--preset", "unassigned"]), 1);
    assert_eq!(lag_warnings(&["issues"]), 0);
    assert_eq!(lag_warnings(&["issues", "--no-pr", "--github"]), 0);

    let human = fixture.run(&["issues", "--no-pr", "--offline"]);
    assert_status(&human, 0);
    assert!(String::from_utf8_lossy(&human.stderr).contains(&format!("Warning: {LAG}")));
    let empty = envelope(
        &fixture.run(&[
            "issues",
            "--no-pr",
            "--search",
            "absent",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(empty["data"], json!([]));
    assert!(!empty["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == LAG));

    // Once GitHub shows the issue as taken, a listing that asks for free
    // issues drops it, and any other listing keeps it with its status.
    let taken = GhIssueStatus::new("org/project", "open", ["al".to_owned()], []);
    cache_status(
        &fixture.store(),
        "org/project",
        77,
        Some(&taken),
        Utc::now(),
    )
    .unwrap();
    let check = |filtered: bool| {
        json!({
            "filtered": filtered, "scope": if filtered { "matching" } else { "listed" },
            "issues": 1, "verified": 1, "taken": 1,
            "taken_by": { "closed": 0, "assignee": 1, "closing_pr": 0, "referencing_pr": 0 },
            "removed": u64::from(filtered), "missing": 0, "unverified": 0, "unchecked": 0,
            "drift": 1, "drift_by": { "assignee": 1, "pr": 0, "closed": 0, "applications": 0 },
        })
    };
    for filter in [
        &["--no-pr"][..],
        &["--unassigned"],
        &["--unassigned", "--no-pr"],
    ] {
        let mut args = vec!["issues", "--github", "--offline", "--json"];
        args.extend(filter);
        let verified = envelope(&fixture.run(&args), 0);
        assert_eq!(verified["data"], json!([]), "{filter:?}");
        assert_eq!(verified["meta"]["github_check"], check(true), "{filter:?}");
        assert_eq!(verified["page"]["total"], 0, "{filter:?}");
        assert_eq!(verified["meta"]["partial"], false, "{filter:?}");
    }
    let annotated = envelope(
        &fixture.run(&["issues", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(annotated["data"][0]["title"], "No PR yet");
    assert_eq!(annotated["data"][0]["github"]["taken_by"], "assignee");
    assert_eq!(annotated["meta"]["github_check"], check(false));
    assert_eq!(annotated["page"]["total"], 1);
    let human = fixture.run(&["issues", "--github", "--offline"]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.ends_with(
            " No PR yet [GitHub: taken: assigned to al]\n\
             Page 1 of 1 · 1 of 1 issue(s)\n\
             GitHub: 1 of 1 listed issue(s) checked · 1 taken (1 assigned) · 1 out of date on Wave (1 assigned)\n"
        ),
        "{stdout}"
    );

    // An issue GitHub could not settle is neither taken nor available: a
    // listing of free issues leaves it out as unchecked, and any other
    // listing shows it without a verdict.
    seed_github(&fixture, "org/project", 77, &unsettled("org/project"));
    let doubt = "GitHub does not say without a token whether open PR else/where#7 closes org/project#77; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to find out";
    let unknown = |filtered: bool| {
        json!({
            "filtered": filtered, "scope": if filtered { "matching" } else { "listed" },
            "issues": 1, "verified": 0, "taken": 0,
            "taken_by": { "closed": 0, "assignee": 0, "closing_pr": 0, "referencing_pr": 0 },
            "removed": 0, "missing": 0, "unverified": 1, "unchecked": 0,
            "drift": 0, "drift_by": { "assignee": 0, "pr": 0, "closed": 0, "applications": 0 },
        })
    };
    let verified = envelope(
        &fixture.run(&["issues", "--no-pr", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(verified["data"], json!([]));
    assert_eq!(verified["meta"]["partial"], true);
    assert_eq!(verified["meta"]["github_check"], unknown(true));
    assert_eq!(
        verified["meta"]["warnings"],
        json!([
            doubt,
            "GitHub verified 0 of 1 matching issues; the 1 it could not check are not listed, see the other warnings",
        ])
    );
    assert_eq!(verified["page"]["total_exact"], false);
    let annotated = envelope(
        &fixture.run(&["issues", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(annotated["meta"]["partial"], true);
    assert_eq!(annotated["meta"]["github_check"], unknown(false));
    assert_eq!(annotated["meta"]["warnings"], json!([doubt]));
    assert_eq!(annotated["data"][0]["github"]["available"], Value::Null);
    assert_eq!(annotated["data"][0]["github"]["taken_by"], Value::Null);
    let human = fixture.run(&["issues", "--github", "--offline"]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.ends_with(
            " No PR yet [GitHub: unknown: open PR else/where#7 may close this issue]\n\
             Page 1 of 1 · 1 of 1 issue(s)\n\
             GitHub: 0 of 1 listed issue(s) checked · none taken · 1 could not be checked\n"
        ),
        "{stdout}"
    );
}

/// `count` open, unassigned issues without a PR: org/project#1 is the
/// most recently updated, #2 the next, and so on.
struct OpenIssues {
    count: u64,
}
impl wave_core::source::WaveSource for OpenIssues {
    fn program(&self, slug: &str) -> anyhow::Result<wave_core::source::Program> {
        Ok(json!({ "id": "stellar-id", "slug": slug }))
    }

    fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<wave_core::source::Wave>> {
        anyhow::bail!("fixture has no waves endpoint")
    }

    fn issues_page(
        &self,
        _: &wave_core::source::RemoteQuery,
        _: Option<&str>,
    ) -> anyhow::Result<wave_core::source::Page<wave_core::source::Issue>> {
        let data = (1..=self.count)
            .map(|number| {
                json!({
                    "id": format!("issue-{number}"), "state": "open",
                    "title": format!("Issue {number}"), "waveProgramId": "stellar-id",
                    "updatedAt": format!("2026-02-{:02}T00:00:00Z", 28 - number),
                    "prLink": null, "assignedApplicant": null,
                    "gitHubIssueNumber": number,
                    "repo": {"gitHubRepoFullName": "org/project"},
                })
            })
            .collect();
        Ok(wave_core::source::Page {
            data,
            total: Some(self.count),
            next_cursor: None,
        })
    }

    fn issue(&self, _: &str) -> anyhow::Result<Option<wave_core::source::Issue>> {
        anyhow::bail!("fixture has no single-issue endpoint")
    }
}

/// Syncs the program's scope as it stands with `count` open issues.
fn sync_open_issues(fixture: &Fixture, count: u64) {
    use wave_core::engine::{Engine, EngineConfig, ListingOptions};
    let mut store = fixture.store();
    Engine::new(&mut store, &OpenIssues { count }, EngineConfig::default())
        .list(
            "stellar",
            &wave_core::filter::Filter::default(),
            ListingOptions {
                full: true,
                ..ListingOptions::default()
            },
        )
        .unwrap();
}

#[test]
fn new_issues_page_through_the_whole_queue_when_github_removes_some() {
    use wave_core::github::GhIssueStatus;

    let fixture = Fixture::new("new-github-pages");
    let sync = |count| sync_open_issues(&fixture, count);
    let new = |page: &'static str, format: &[&'static str]| {
        let mut args = vec![
            "issues",
            "--unassigned",
            "--new-since-last",
            "--github",
            "--limit",
            "4",
            "--page",
            page,
            "--offline",
        ];
        args.extend(format);
        fixture.run(&args)
    };
    let json = &["--json"][..];
    sync(1);
    assert_eq!(envelope(&new("1", json), 0)["data"], json!([]));

    // Six new issues. GitHub shows #2 and #3 as taken, cannot settle #5,
    // and confirms the others as free.
    sync(7);
    let free = GhIssueStatus::new("org/project", "open", [], []);
    let taken = GhIssueStatus::new("org/project", "open", [], [closing_pr("org/project", 90)]);
    for (number, status) in [(2, &taken), (3, &taken), (4, &free), (6, &free), (7, &free)] {
        seed_github(&fixture, "org/project", number, status);
    }
    seed_github(&fixture, "org/project", 5, &unsettled("org/project"));

    // Without --github the queue is a page of four and a page of two. With
    // it the first page keeps one row: two are taken, and the one GitHub
    // could not settle is neither listed nor counted. The second page is
    // still there, and the page says so.
    const DOUBT: &str = "GitHub does not say without a token whether open PR else/where#7 closes org/project#5; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to find out";
    const WAITING: &str =
        "it could not check are not listed and wait for the next run, see the other warnings";
    let first = envelope(&new("1", json), 10);
    assert_eq!(ids(&first), ["issue-4"]);
    assert_eq!(first["data"][0]["github"]["available"], true);
    assert_eq!(
        first["page"],
        json!({
            "page": 1, "limit": 4, "total": 3, "total_exact": false,
            "pages": 2, "next_page": 2,
        })
    );
    assert_eq!(
        first["meta"]["github_check"],
        json!({
            "filtered": true, "scope": "new", "issues": 4, "verified": 3, "taken": 2,
            "taken_by": { "closed": 0, "assignee": 0, "closing_pr": 2, "referencing_pr": 0 },
            "removed": 2, "missing": 0, "unverified": 1, "unchecked": 0,
            "drift": 2, "drift_by": { "assignee": 0, "pr": 2, "closed": 0, "applications": 0 },
        })
    );
    assert_eq!(first["meta"]["partial"], true);
    assert_eq!(
        first["meta"]["warnings"],
        json!([
            DOUBT,
            format!("GitHub verified 3 of 4 new issues; the 1 {WAITING}")
        ])
    );

    let second = envelope(&new("2", json), 10);
    assert_eq!(ids(&second), ["issue-6", "issue-7"]);
    assert_eq!(second["page"]["next_page"], Value::Null);
    assert_eq!(second["page"]["pages"], 2);
    assert_eq!(second["page"]["total_exact"], false);
    assert_eq!(second["meta"]["partial"], false);

    // Revisiting a delivered page yields no rows to check, but the queue
    // still counts positions from other pages. Its size is still inexact.
    let repeat = envelope(&new("2", json), 0);
    assert_eq!(repeat["data"], json!([]));
    assert_eq!(repeat["page"]["total_exact"], false);
    assert_eq!(repeat["page"]["pages"], 2);

    // The issue GitHub could not check was not delivered: every later run
    // tries it again. While GitHub confirms nothing, nothing is reported as
    // new, so the run does not exit with the "new issues" code.
    for _ in 0..2 {
        let retried = envelope(&new("1", json), 1);
        assert_eq!(retried["data"], json!([]));
        assert_eq!(retried["meta"]["partial"], true);
        assert_eq!(retried["meta"]["github_check"]["issues"], 1);
        assert_eq!(retried["meta"]["github_check"]["verified"], 0);
        assert_eq!(retried["meta"]["github_check"]["unverified"], 1);
        assert_eq!(
            retried["meta"]["warnings"],
            json!([
                DOUBT,
                format!("GitHub verified 0 of 1 new issues; the 1 {WAITING}")
            ])
        );
        assert_eq!(retried["page"]["total"], 0);
        assert_eq!(retried["page"]["next_page"], Value::Null);
    }
    // Once GitHub can tell, it is delivered, once.
    seed_github(&fixture, "org/project", 5, &free);
    let delivered = envelope(&new("1", json), 10);
    assert_eq!(ids(&delivered), ["issue-5"]);
    assert_eq!(delivered["data"][0]["github"]["available"], true);
    assert_eq!(delivered["meta"]["partial"], false);
    assert_eq!(delivered["page"]["total"], 1);
    assert_eq!(envelope(&new("1", json), 0)["data"], json!([]));

    // The footer of a page GitHub thinned out points onwards too, and the
    // row that waits is not shown.
    sync(1);
    assert_eq!(envelope(&new("1", json), 0)["data"], json!([]));
    sync(7);
    seed_github(&fixture, "org/project", 5, &unsettled("org/project"));
    let human = new("1", &[]);
    assert_status(&human, 10);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        // Only one of the three remaining candidates is confirmed here.
        stdout
            .contains("\nPage 1 · 1 of 3 candidate issue(s) across queue pages · next: --page 2\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "\nGitHub: 3 of 4 new issue(s) checked · 2 taken and left out (2 open PR) · 1 could not be checked and wait for the next run · 2 out of date on Wave (2 open PR)\n"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(" Issue 4 [GitHub: available]\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("Issue 5"), "{stdout}");
    assert_eq!(ids(&envelope(&new("2", json), 10)), ["issue-6", "issue-7"]);

    // A waiting issue that turns out to be taken is consumed and dropped.
    seed_github(&fixture, "org/project", 5, &taken);
    let dropped = envelope(&new("1", json), 0);
    assert_eq!(dropped["data"], json!([]));
    assert_eq!(dropped["meta"]["partial"], false);
    assert_eq!(dropped["meta"]["github_check"]["removed"], 1);
    let done = envelope(&new("1", json), 0);
    assert_eq!(done["data"], json!([]));
    assert_eq!(done["meta"].get("github_check"), None);
}

#[test]
fn issues_github_has_no_record_of_are_left_out_for_good() {
    use wave_core::github::{cache_status, GhIssueStatus};

    let fixture = Fixture::new("github-missing");
    let free = GhIssueStatus::new("org/project", "open", [], []);
    // GitHub's answer that there is no such issue, as a check caches it.
    let gone = |number| {
        cache_status(&fixture.store(), "org/project", number, None, Utc::now()).unwrap();
    };
    let new = || {
        fixture.run(&[
            "issues",
            "--unassigned",
            "--new-since-last",
            "--github",
            "--offline",
            "--json",
        ])
    };
    let counts = |output: &Value| {
        let check = &output["meta"]["github_check"];
        let count = |field: &str| check[field].as_u64().unwrap();
        // Every issue handed to the check has exactly one outcome.
        assert_eq!(
            count("issues"),
            count("verified") + count("missing") + count("unverified") + count("unchecked"),
            "{check}"
        );
        (
            count("issues"),
            count("verified"),
            count("missing"),
            count("unverified"),
        )
    };
    const GONE: &str = "GitHub issue org/project#2 is unavailable";
    const DOUBT: &str = "GitHub does not say without a token whether open PR else/where#7 closes org/project#3; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to find out";

    sync_open_issues(&fixture, 1);
    assert_eq!(envelope(&new(), 0)["data"], json!([]));

    // Three new issues: GitHub has no #2, cannot settle #3, and confirms #4.
    sync_open_issues(&fixture, 4);
    seed_github(&fixture, "org/project", 1, &free);
    gone(2);
    seed_github(&fixture, "org/project", 3, &unsettled("org/project"));
    seed_github(&fixture, "org/project", 4, &free);
    let first = envelope(&new(), 10);
    assert_eq!(ids(&first), ["issue-4"]);
    assert_eq!(counts(&first), (3, 1, 1, 1));
    assert_eq!(first["meta"]["github_check"]["removed"], 0);
    // Only the one that may yet be confirmed makes the result partial.
    assert_eq!(first["meta"]["partial"], true);
    assert_eq!(
        first["meta"]["warnings"],
        json!([
            "1 new issue(s) not found on GitHub and left out, see the other warnings",
            DOUBT,
            GONE,
            "GitHub verified 1 of 2 new issues; the 1 it could not check are not listed and wait for the next run, see the other warnings",
        ])
    );
    assert_eq!(first["page"]["total"], 1);

    // The next run asks about the waiting issue again, and no longer
    // about the one GitHub does not have.
    let second = envelope(&new(), 1);
    assert_eq!(second["data"], json!([]));
    assert_eq!(counts(&second), (1, 0, 0, 1));
    assert_eq!(second["meta"]["partial"], true);
    assert_eq!(second["meta"]["warnings"][0], DOUBT);

    // Once GitHub says it has no such issue either, the run is complete:
    // nothing new, nothing waiting, no failure.
    gone(3);
    let third = envelope(&new(), 0);
    assert_eq!(third["data"], json!([]));
    assert_eq!(third["meta"]["partial"], false);
    assert_eq!(counts(&third), (1, 0, 1, 0));
    assert_eq!(
        third["meta"]["warnings"],
        json!([
            "1 new issue(s) not found on GitHub and left out, see the other warnings",
            "GitHub issue org/project#3 is unavailable",
        ])
    );
    assert_eq!(third["page"]["total"], 0);
    assert_eq!(third["page"].get("total_exact"), None);
    let fourth = envelope(&new(), 0);
    assert_eq!(fourth["data"], json!([]));
    assert_eq!(fourth["meta"].get("github_check"), None);

    // A listing of free issues leaves the two out and is complete.
    let listing = envelope(
        &fixture.run(&["issues", "--unassigned", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(ids(&listing), ["issue-1", "issue-4"]);
    assert_eq!(listing["meta"]["partial"], false);
    assert_eq!(counts(&listing), (4, 2, 2, 0));
    assert_eq!(
        listing["meta"]["github_check"],
        json!({
            "filtered": true, "scope": "matching", "issues": 4, "verified": 2, "taken": 0,
            "taken_by": { "closed": 0, "assignee": 0, "closing_pr": 0, "referencing_pr": 0 },
            "removed": 0, "missing": 2, "unverified": 0, "unchecked": 0,
            "drift": 0, "drift_by": { "assignee": 0, "pr": 0, "closed": 0, "applications": 0 },
        })
    );
    assert_eq!(
        listing["page"],
        json!({ "page": 1, "limit": 20, "total": 2, "pages": 1, "next_page": null })
    );
    let human = fixture.run(&["issues", "--unassigned", "--github", "--offline"]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.ends_with(
            "\nPage 1 of 1 · 2 of 2 issue(s)\n\
             GitHub: 2 of 4 matching issue(s) checked · none taken · 2 not found on GitHub and left out\n"
        ),
        "{stdout}"
    );
    let rollup = envelope(
        &fixture.run(&[
            "issues",
            "--unassigned",
            "--group-by",
            "repo",
            "--github",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(rollup["data"][0]["issues"], 2);
    assert_eq!(rollup["meta"]["partial"], false);

    // Where GitHub only annotates, the row stays and says so.
    let annotated = envelope(
        &fixture.run(&["issues", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(annotated["meta"]["partial"], false);
    assert_eq!(counts(&annotated), (4, 2, 2, 0));
    let rows = annotated["data"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        let missing = matches!(row["id"].as_str(), Some("issue-2" | "issue-3"));
        assert_eq!(row["github"].is_null(), missing, "{row}");
        assert_eq!(
            row.get("github_missing"),
            missing.then_some(&json!(true)),
            "{row}"
        );
    }
    let human = fixture.run(&["issues", "--github", "--offline"]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains(" Issue 2 [GitHub: not found]\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(" Issue 1 [GitHub: available]\n"),
        "{stdout}"
    );
    assert!(
        stdout.ends_with(
            "GitHub: 2 of 4 listed issue(s) checked · none taken · 2 not found on GitHub\n"
        ),
        "{stdout}"
    );
}

#[test]
fn repos_lists_cached_program_repositories_for_humans_and_machines() {
    use wave_core::{
        engine::{Engine, EngineConfig, Freshness, RepoOptions},
        source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    };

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

        fn program_repos(
            &self,
            program_id: &str,
            query: &RepoQuery,
        ) -> anyhow::Result<Page<Value>> {
            assert_eq!(program_id, "stellar-id");
            assert_eq!(query.search.as_deref(), Some("project"));
            assert_eq!(query.languages, ["rust"]);
            // The whole matching catalogue is fetched, whatever the page size.
            assert_eq!((query.limit, query.page), (100, 1));
            let record = |id: &str, name: &str, issues: u64, languages: Value| {
                json!({
                    "id": format!("program-repo-{id}"),
                    "issueCount": issues,
                    "pointsRemaining": 24400,
                    "futureField": "preserved",
                    "repo": { "id": id, "gitHubRepoFullName": name, "languages": languages },
                })
            };
            // A search is fetched in Wave's issue-count order like any listing.
            assert!(query.sort.is_some());
            Ok(Page {
                data: vec![
                    record(
                        "project-id",
                        "org/project",
                        19,
                        json!({ "CSS": 5, "Rust": 900, "TypeScript": 100 }),
                    ),
                    record(
                        "small-id",
                        "org/project-docs-with-a-name-longer-than-forty-characters",
                        2,
                        json!({ "Rust": 10 }),
                    ),
                ],
                total: Some(2),
                next_cursor: None,
            })
        }
    }

    let fixture = Fixture::new("repos");
    {
        let mut store = fixture.store();
        let mut engine = Engine::new(&mut store, &Source, EngineConfig::default());
        engine
            .ranked_repos(
                "stellar",
                &RepoOptions {
                    freshness: Freshness::Fresh,
                    search: Some("project".into()),
                    languages: vec!["Rust".into()],
                    ..RepoOptions::default()
                },
            )
            .unwrap();
    }
    let args = [
        "repos",
        "--search",
        "project",
        "--language",
        "Rust",
        "--offline",
    ];

    let human = fixture.run(&args);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[0].starts_with("REPO"), "{stdout}");
    assert!(
        lines[0].contains(" ALL OPEN AVAILABLE WEIGHTED PTS POINTS LEFT "),
        "{stdout}"
    );
    assert!(lines[0].contains(" MULT  LANGUAGES "));
    assert!(lines[0].ends_with("TAGS"));
    assert!(lines[1].starts_with("org/project "), "{stdout}");
    // Wave's count and budget, with placeholders for the available issues
    // that no synced scope has counted yet.
    assert_eq!(
        lines[1].split_whitespace().take(5).collect::<Vec<_>>(),
        ["org/project", "19", "-", "-", "24400"]
    );
    assert!(lines[1].contains("  Rust, TypeScript, CSS "), "{stdout}");
    // Records without a multiplier or tags show placeholders.
    assert!(lines[1].ends_with(" -"), "{stdout}");
    // Long names stay complete so they can be pasted into `issues --repo`.
    assert!(
        lines[2].starts_with("org/project-docs-with-a-name-longer-than-forty-characters "),
        "{stdout}"
    );
    assert_eq!(
        lines[3],
        "Page 1 of 1 · 2 of 2 repositories · use one with: dwave issues --repo OWNER/REPO"
    );
    // One hint says which command fills the placeholders, and its cost.
    const HINT: &str = "available-issue counts are unknown until that scope is synced; run: dwave sync --unassigned --no-pr --program stellar (1 request per 100 available issues)";
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert_eq!(stderr.matches("Warning: ").count(), 1, "{stderr}");
    assert!(stderr.contains(&format!("Warning: {HINT}\n")), "{stderr}");
    assert!(!stderr.contains("Partial results"), "{stderr}");

    let mut json_args = args.to_vec();
    json_args.push("--json");
    let listing = envelope(&fixture.run(&json_args), 0);
    assert_eq!(listing["meta"]["program"], "stellar");
    assert_eq!(listing["meta"]["partial"], false);
    assert_eq!(listing["meta"]["warnings"], json!([HINT]));
    assert_eq!(
        listing["page"],
        json!({ "page": 1, "limit": 20, "total": 2, "pages": 1, "next_page": null })
    );
    assert_eq!(listing["data"][0]["repo"]["id"], "project-id");
    assert_eq!(listing["data"][0]["futureField"], "preserved");
    // Unknown availability is an explicit null, not a missing field or a zero.
    assert_eq!(
        listing["data"][0].get("dwave_available"),
        Some(&Value::Null)
    );
    assert_eq!(
        listing["data"][1]["repo"]["gitHubRepoFullName"],
        "org/project-docs-with-a-name-longer-than-forty-characters"
    );

    json_args.pop();
    json_args.push("--ndjson");
    let ndjson = fixture.run(&json_args);
    assert_status(&ndjson, 0);
    let records: Vec<Value> = String::from_utf8_lossy(&ndjson.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["data"][0]["repo"]["id"], "small-id");

    // The cached catalogue serves any sort key and page size.
    let mut resorted = args.to_vec();
    resorted.extend(["--sort", "stars", "--limit", "1", "--json"]);
    let resorted = envelope(&fixture.run(&resorted), 0);
    assert_eq!(resorted["meta"]["partial"], false);
    assert_eq!(resorted["page"]["total"], 2);
    assert_eq!(resorted["page"]["next_page"], 2);

    // A different query is not cached; offline reports that instead of guessing.
    let uncached = envelope(&fixture.run(&["repos", "--offline", "--json"]), 0);
    assert_eq!(uncached["data"], json!([]));
    assert_eq!(uncached["meta"]["partial"], true);

    for limit in ["0", "101"] {
        assert_status(&fixture.run(&["repos", "--limit", limit, "--offline"]), 2);
    }
}

#[test]
fn repos_without_a_wave_total_page_over_the_whole_fetched_catalogue() {
    use wave_core::{
        engine::{Engine, EngineConfig, Freshness, RepoOptions},
        source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    };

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

        fn program_repos(&self, _: &str, query: &RepoQuery) -> anyhow::Result<Page<Value>> {
            // Three pages with no total; Wave only reports whether more follow.
            assert!(query.page <= 3, "the catalogue ends at Wave's last page");
            let data = (0..2)
                .map(|slot| {
                    let index = (query.page - 1) * 2 + slot;
                    json!({
                        "id": format!("program-repo-{index}"),
                        "issueCount": index,
                        "repo": { "gitHubRepoFullName": format!("org/repo-{index}") },
                    })
                })
                .collect();
            Ok(Page {
                data,
                total: None,
                next_cursor: (query.page < 3).then(|| (query.page + 1).to_string()),
            })
        }
    }

    let fixture = Fixture::new("repos-no-total");
    {
        let mut store = fixture.store();
        let mut engine = Engine::new(&mut store, &Source, EngineConfig::default());
        let options = RepoOptions {
            freshness: Freshness::Fresh,
            ..RepoOptions::default()
        };
        engine.ranked_repos("stellar", &options).unwrap();
    }
    let first = envelope(
        &fixture.run(&["repos", "--limit", "2", "--offline", "--json"]),
        0,
    );
    assert_eq!(
        first["page"],
        json!({ "page": 1, "limit": 2, "total": 6, "pages": 3, "next_page": 2 })
    );
    // The busiest repositories came last from Wave and are listed first.
    assert_eq!(first["data"][0]["repo"]["gitHubRepoFullName"], "org/repo-5");
    assert_eq!(first["meta"]["partial"], false);
}

#[test]
fn repos_pages_through_a_program_and_shows_multipliers_and_tags() {
    use wave_core::{
        engine::{Engine, EngineConfig, Freshness, RepoOptions},
        source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    };

    // Wave pins a repository ahead of its sort key, so its pages are not the
    // globally sorted ones: the busiest repository arrives on the last page.
    const WAVE_ORDER: [u64; 5] = [3, 1, 4, 2, 0];
    fn record(index: u64) -> Value {
        json!({
            "id": format!("program-repo-{index}"),
            "issueCount": 10 - index,
            "pointsRemaining": 1000,
            "pointsMultiplier": if index == 2 { json!(2) } else { json!(null) },
            "repo": {
                "id": format!("repo-{index}"),
                "gitHubRepoFullName": format!("org/repo-{index}"),
                "languages": { "Rust": 10 },
                "tags": if index == 2 {
                    json!([
                        { "id": "t1", "name": "Build On Stellar Hackathon - IBW 2026", "color": "#000", "imageUrl": null },
                        { "id": "t2", "name": "DeFi", "color": "#fff", "imageUrl": null },
                    ])
                } else {
                    json!([])
                },
            },
        })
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

        fn program_repos(
            &self,
            program_id: &str,
            query: &RepoQuery,
        ) -> anyhow::Result<Page<Value>> {
            assert_eq!(program_id, "stellar-id");
            // This Wave serves two repositories per page.
            let first = (query.page as usize - 1) * 2;
            let data: Vec<_> = WAVE_ORDER
                .iter()
                .skip(first)
                .take(2)
                .map(|index| record(*index))
                .collect();
            Ok(Page {
                data,
                total: Some(WAVE_ORDER.len() as u64),
                next_cursor: (first + 2 < WAVE_ORDER.len()).then(|| (query.page + 1).to_string()),
            })
        }
    }

    let fixture = Fixture::new("repos-pages");
    {
        let mut store = fixture.store();
        let mut engine = Engine::new(&mut store, &Source, EngineConfig::default());
        let options = RepoOptions {
            freshness: Freshness::Fresh,
            ..RepoOptions::default()
        };
        engine.ranked_repos("stellar", &options).unwrap();
        let search = RepoOptions {
            search: Some("REPO-3".into()),
            ..options
        };
        engine.ranked_repos("stellar", &search).unwrap();
    }
    let names = |listing: &Value| -> Vec<String> {
        listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| {
                record["repo"]["gitHubRepoFullName"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    };
    let searched = |page: &str, sort: Option<&str>| {
        let mut args = vec![
            "repos",
            "--search",
            "REPO-3",
            "--limit",
            "2",
            "--page",
            page,
            "--offline",
            "--json",
        ];
        args.extend(sort.map(|sort| ["--sort", sort]).into_iter().flatten());
        names(&envelope(&fixture.run(&args), 0))
    };
    // Without --sort the closest name match leads, though Wave sent it later
    // and with fewer issues; the loose matches follow by issue count.
    assert_eq!(searched("1", None), ["org/repo-3", "org/repo-0"]);
    assert_eq!(searched("2", None), ["org/repo-1", "org/repo-2"]);
    assert_eq!(searched("3", None), ["org/repo-4"]);
    // An explicit key sorts every match.
    assert_eq!(searched("1", Some("issues")), ["org/repo-0", "org/repo-1"]);
    assert_eq!(searched("3", Some("issues")), ["org/repo-4"]);

    let run = |page: &str, json: bool| {
        let mut args = vec!["repos", "--limit", "2", "--page", page, "--offline"];
        if json {
            args.push("--json");
        }
        fixture.run(&args)
    };

    // Page 2 continues exactly where page 1 stopped.
    let first = envelope(&run("1", true), 0);
    assert_eq!(first["data"][0], {
        let mut top = record(0);
        top["dwave_available"] = Value::Null;
        top["dwave_authorship"] = Value::Null;
        top
    });
    assert_eq!(first["data"][1]["repo"]["gitHubRepoFullName"], "org/repo-1");
    let second = envelope(&run("2", true), 0);
    assert_eq!(
        second["page"],
        json!({ "page": 2, "limit": 2, "total": 5, "pages": 3, "next_page": 3 })
    );
    assert_eq!(second["meta"]["partial"], false);
    let names: Vec<_> = second["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["repo"]["gitHubRepoFullName"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["org/repo-2", "org/repo-3"]);
    // JSON keeps Wave's record and adds only dwave's own fields to it.
    let mut wave_record = second["data"][0].clone();
    assert_eq!(
        wave_record
            .as_object_mut()
            .unwrap()
            .remove("dwave_available"),
        Some(Value::Null)
    );
    assert_eq!(
        wave_record
            .as_object_mut()
            .unwrap()
            .remove("dwave_authorship"),
        Some(Value::Null)
    );
    assert_eq!(wave_record, record(2));

    let human = run("2", false);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[1].starts_with("org/repo-2 "), "{stdout}");
    assert!(lines[1].contains(" 2x  Rust "), "{stdout}");
    assert!(
        lines[1].ends_with(" Build On Stellar Hackathon - IBW 2026, …"),
        "{stdout}"
    );
    assert!(lines[2].starts_with("org/repo-3 "), "{stdout}");
    assert!(lines[2].contains(" -  Rust "), "{stdout}");
    assert_eq!(
        lines[3],
        "Page 2 of 3 · 2 of 5 repositories · next: --page 3 · use one with: dwave issues --repo OWNER/REPO"
    );

    let last = run("3", false);
    assert_status(&last, 0);
    let stdout = String::from_utf8_lossy(&last.stdout);
    assert_eq!(
        stdout.lines().last(),
        Some("Page 3 of 3 · 1 of 5 repositories · use one with: dwave issues --repo OWNER/REPO")
    );
    let last = envelope(&run("3", true), 0);
    assert_eq!(last["page"]["next_page"], Value::Null);

    let beyond = run("4", false);
    assert_status(&beyond, 0);
    assert_eq!(
        String::from_utf8_lossy(&beyond.stdout).lines().last(),
        Some("No repositories on page 4 of 3")
    );

    assert_status(&run("0", false), 2);
}

#[test]
fn repos_show_and_sort_by_available_issues_from_the_synced_scope() {
    use wave_core::{
        engine::{Engine, EngineConfig, RepoOptions},
        source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource},
    };

    const LONG: &str = "org/other-project-with-a-name-longer-than-forty";
    struct Source;
    impl WaveSource for Source {
        fn program(&self, _: &str) -> anyhow::Result<Program> {
            anyhow::bail!("the program is already cached")
        }

        fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
            anyhow::bail!("fixture has no waves endpoint")
        }

        fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> anyhow::Result<Page<Issue>> {
            anyhow::bail!("a plain repository listing never syncs issues")
        }

        fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
            anyhow::bail!("fixture has no single-issue endpoint")
        }

        fn program_repos(&self, _: &str, _: &RepoQuery) -> anyhow::Result<Page<Value>> {
            let record = |name: &str, id: Value, open: u64| {
                json!({
                    "id": format!("program-repo-{name}"),
                    "issueCount": open,
                    "pointsRemaining": 5000,
                    "repo": { "id": id, "gitHubRepoFullName": name },
                })
            };
            Ok(Page {
                data: vec![
                    // Wave counts every open issue, taken or not.
                    record("org/idle", json!("org/idle-id"), 90),
                    record("org/project", json!("org/project-id"), 40),
                    // Without a UUID the repository still joins by its name.
                    record(&LONG.to_uppercase(), Value::Null, 7),
                ],
                total: Some(3),
                next_cursor: None,
            })
        }
    }

    let fixture = synced_unassigned_scope("repos-available");
    {
        let mut store = fixture.store();
        let mut engine = Engine::new(&mut store, &Source, EngineConfig::default());
        engine
            .ranked_repos("stellar", &RepoOptions::default())
            .unwrap();
    }

    let human = fixture.run(&["repos", "--offline"]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    let cells = |line: &str| {
        line.split_whitespace()
            .take(5)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // REPO, ALL OPEN, AVAILABLE, WEIGHTED PTS, POINTS LEFT.
    assert_eq!(cells(lines[1]), ["org/idle", "90", "0", "0", "5000"]);
    assert_eq!(cells(lines[2]), ["org/project", "40", "2", "700", "5000"]);
    assert_eq!(
        cells(lines[3]),
        [LONG.to_uppercase().as_str(), "7", "1", "450", "5000"]
    );
    // A name over 40 characters widens the column for the header and all rows.
    for line in &lines[1..4] {
        assert_eq!(line.find(" 5000 "), lines[1].find(" 5000 "), "{stdout}");
    }
    assert_eq!(
        lines[0].find("POINTS LEFT").map(|start| start + 11),
        lines[1].find(" 5000 ").map(|start| start + 5),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(!stderr.contains("Warning"), "{stderr}");

    let ranked = envelope(
        &fixture.run(&["repos", "--sort", "available", "--offline", "--json"]),
        0,
    );
    assert_eq!(ranked["meta"]["partial"], false);
    assert_eq!(ranked["meta"]["warnings"], json!([]));
    let names: Vec<_> = ranked["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["repo"]["gitHubRepoFullName"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["org/project", &LONG.to_uppercase(), "org/idle"]);
    let available = &ranked["data"][0]["dwave_available"];
    assert_eq!(available["issues"], 2);
    assert_eq!(available["points"], 600);
    assert_eq!(available["weighted_points"], 700);
    assert!(available["as_of"].is_string());
    assert_eq!(available.as_object().unwrap().len(), 4);
    assert_eq!(ranked["data"][2]["dwave_available"]["issues"], 0);

    let weighted = envelope(
        &fixture.run(&[
            "repos",
            "--sort",
            "weighted",
            "--limit",
            "1",
            "--page",
            "2",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(
        weighted["data"][0]["dwave_available"]["weighted_points"],
        450
    );
    assert_eq!(
        weighted["page"],
        json!({ "page": 2, "limit": 1, "total": 3, "pages": 3, "next_page": 3 })
    );
}

/// Seeds the cache the way `dwave sync --scope unassigned` would.
fn synced_unassigned_scope(name: &str) -> Fixture {
    synced_unassigned_scope_with(name, Vec::new())
}

fn unassigned_row(id: &str, repo: &str, points: u32, multiplier: Value) -> Value {
    json!({
        "id": id, "state": "open", "title": format!("Issue {id}"),
        "waveProgramId": "stellar-id", "updatedAt": "2026-02-20T00:00:00Z",
        "points": points, "pointsMultiplier": multiplier,
        "prLink": null, "assignedApplicant": null, "assignees": [],
        "gitHubIssueNumber": 1, "repo": { "id": format!("{repo}-id"), "gitHubRepoFullName": repo },
    })
}

/// The unassigned scope of [`synced_unassigned_scope`] plus `extra` rows.
fn synced_unassigned_scope_with(name: &str, extra: Vec<Value>) -> Fixture {
    use wave_core::{
        engine::{Engine, EngineConfig, ListingOptions},
        filter::Filter,
        source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    };

    struct Source(Vec<Value>);
    impl WaveSource for Source {
        fn program(&self, slug: &str) -> anyhow::Result<Program> {
            Ok(json!({ "id": "stellar-id", "slug": slug }))
        }

        fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
            anyhow::bail!("fixture has no waves endpoint")
        }

        fn issues_page(
            &self,
            query: &RemoteQuery,
            cursor: Option<&str>,
        ) -> anyhow::Result<Page<Issue>> {
            let offset: usize = cursor.unwrap_or("0").parse()?;
            let data: Vec<_> = self
                .0
                .iter()
                .skip(offset)
                .take(query.limit as usize)
                .cloned()
                .collect();
            let end = offset + data.len();
            Ok(Page {
                data,
                total: Some(self.0.len() as u64),
                next_cursor: (end < self.0.len()).then(|| end.to_string()),
            })
        }

        fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
            anyhow::bail!("fixture has no single-issue endpoint")
        }
    }

    let issue = unassigned_row;
    let mut with_pr = issue("with-pr", "org/project", 900, json!(1));
    with_pr["prLink"] = json!("https://github.com/org/project/pull/1");
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let mut rows = vec![
        issue("one", "org/project", 500, json!(1)),
        issue("two", "org/project", 100, json!(2)),
        issue(
            "three",
            "org/other-project-with-a-name-longer-than-forty",
            300,
            json!(1.5),
        ),
        with_pr,
    ];
    rows.extend(extra);
    Engine::new(&mut store, &Source(rows), EngineConfig::default())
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
    fixture
}

#[test]
fn group_by_repo_rolls_up_the_whole_synced_scope_offline() {
    const LONG: &str = "org/other-project-with-a-name-longer-than-forty";
    let fixture = synced_unassigned_scope("group-by-repo");
    let args = [
        "issues",
        "--preset",
        "unassigned",
        "--group-by",
        "repo",
        "--offline",
    ];

    let human = fixture.run(&args);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    assert!(lines[0].starts_with("REPO"), "{stdout}");
    assert!(lines[0].ends_with("ISSUES  POINTS WEIGHTED"), "{stdout}");
    let cells = |line: &str| {
        line.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(cells(lines[1]), ["org/project", "2", "600", "700"]);
    // Long names stay complete so they can be pasted into `issues --repo`.
    assert_eq!(cells(lines[2]), [LONG, "1", "300", "450"]);
    assert_eq!(
        lines[3],
        "2 repositories · 3 issues · drill in with: dwave issues --repo OWNER/REPO"
    );
    assert!(String::from_utf8_lossy(&human.stderr).contains("counts may include issues"));

    let mut json_args = args.to_vec();
    json_args.push("--json");
    let rollup = envelope(&fixture.run(&json_args), 0);
    assert_eq!(rollup["meta"]["partial"], false);
    assert_eq!(
        rollup["data"],
        json!([
            { "repo": "org/project", "repo_id": "org/project-id", "issues": 2, "points": 600, "weighted_points": 700 },
            { "repo": LONG, "repo_id": format!("{LONG}-id"), "issues": 1, "points": 300, "weighted_points": 450 },
        ])
    );
    assert_eq!(
        rollup["page"],
        json!({ "page": 1, "limit": 2, "total": 2, "pages": 1, "next_page": null })
    );

    // Explicit --limit and --page window the groups, not the issues.
    json_args.extend(["--limit", "1", "--page", "2"]);
    let paged = envelope(&fixture.run(&json_args), 0);
    assert_eq!(paged["data"].as_array().unwrap().len(), 1);
    assert_eq!(paged["data"][0]["repo"], LONG);
    assert_eq!(
        paged["page"],
        json!({ "page": 2, "limit": 1, "total": 2, "pages": 2, "next_page": null })
    );
    let mut paged_args = args.to_vec();
    paged_args.extend(["--limit", "1", "--page", "2"]);
    let paged = fixture.run(&paged_args);
    assert!(String::from_utf8_lossy(&paged.stdout).ends_with(
        "Page 2 of 2 · 1 of 2 repositories · 3 issues · drill in with: dwave issues --repo OWNER/REPO\n"
    ));
}

#[test]
fn weighted_sort_ranks_issues_and_groups_before_paging() {
    let fixture = synced_unassigned_scope_with(
        "weighted-sort",
        vec![unassigned_row("boosted", "org/boosted", 200, json!(4))],
    );
    let run = |extra: &[&str]| {
        let mut args = vec![
            "issues",
            "--preset",
            "unassigned",
            "--offline",
            "--limit",
            "1",
        ];
        args.extend(extra);
        fixture.run(&args)
    };
    let raw = envelope(&run(&["--sort", "points", "--json"]), 0);
    assert_eq!(raw["data"][0]["id"], "one");
    assert!(raw["data"][0].get("dwave_weighted_points").is_none());

    let first = envelope(&run(&["--sort", "weighted", "--json"]), 0);
    assert_eq!(first["page"]["total"], 4);
    assert_eq!(first["data"][0]["id"], "boosted");
    assert_eq!(first["data"][0]["points"], 200);
    assert_eq!(first["data"][0]["dwave_weighted_points"], 800);
    let second = envelope(&run(&["--sort", "weighted", "--json", "--page", "2"]), 0);
    assert_eq!(second["data"][0]["id"], "one");
    let groups = envelope(
        &run(&["--sort", "weighted", "--group-by", "repo", "--json"]),
        0,
    );
    assert_eq!(groups["data"][0]["repo"], "org/boosted");
    assert_eq!(groups["data"][0]["weighted_points"], 800);
    assert_eq!(groups["page"]["total"], 3);

    let table = run(&["--sort", "weighted"]);
    assert_status(&table, 0);
    let stdout = String::from_utf8_lossy(&table.stdout);
    assert!(stdout.lines().next().unwrap().contains("WEIGHTED"));
    assert!(stdout
        .lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .any(|s| s == "800"));
}

#[test]
fn group_by_repo_orders_groups_by_an_explicit_sort() {
    const LONG: &str = "org/other-project-with-a-name-longer-than-forty";
    // One 1000-point issue: fewer issues than org/project but more points.
    let mut big = unassigned_row("big", "org/big", 1000, json!(1));
    big["updatedAt"] = json!("2026-01-01T00:00:00Z");
    big["createdAt"] = json!("2026-02-01T00:00:00Z");
    let fixture = synced_unassigned_scope_with("group-by-sort", vec![big]);
    let order = |sort: Option<&str>| {
        let mut args = vec![
            "issues",
            "--preset",
            "unassigned",
            "--group-by",
            "repo",
            "--offline",
            "--json",
        ];
        if let Some(sort) = sort {
            args.extend(["--sort", sort]);
        }
        let rollup = envelope(&fixture.run(&args), 0);
        rollup["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|group| group["repo"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    // Without --sort: issue count, then weighted points (1000 > 450).
    assert_eq!(order(None), ["org/project", "org/big", LONG]);
    assert_eq!(order(Some("points")), ["org/big", "org/project", LONG]);
    // org/big's only issue is the oldest update; the others tie, so the
    // default order breaks the tie.
    assert_eq!(order(Some("updated")), ["org/project", LONG, "org/big"]);
    // Only org/big has a createdAt; groups without one sort last.
    assert_eq!(order(Some("created")), ["org/big", "org/project", LONG]);

    // Paging windows the sorted groups.
    let paged = envelope(
        &fixture.run(&[
            "issues",
            "--preset",
            "unassigned",
            "--group-by",
            "repo",
            "--sort",
            "points",
            "--limit",
            "1",
            "--page",
            "2",
            "--offline",
            "--json",
        ]),
        0,
    );
    assert_eq!(paged["data"][0]["repo"], "org/project");
    assert_eq!(paged["data"][0]["points"], 600);

    let human = fixture.run(&[
        "issues",
        "--preset",
        "unassigned",
        "--group-by",
        "repo",
        "--sort",
        "points",
        "--offline",
    ]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[1].starts_with("org/big "), "{stdout}");
    assert!(lines[2].starts_with("org/project "), "{stdout}");
}

#[test]
fn all_streams_every_matching_issue_as_ndjson_offline() {
    let fixture = synced_unassigned_scope("all-ndjson");
    let output = fixture.run(&[
        "issues",
        "--preset",
        "unassigned",
        "--all",
        "--ndjson",
        "--offline",
    ]);
    assert_status(&output, 0);
    let records: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 3);
    let mut ids: Vec<_> = records
        .iter()
        .map(|record| {
            assert_eq!(record["schema"], "dwave/v1");
            assert_eq!(record["meta"]["requests"], 0);
            assert_eq!(
                record["page"],
                json!({ "page": 1, "limit": 3, "total": 3, "pages": 1, "next_page": null })
            );
            record["data"][0]["id"].as_str().unwrap().to_owned()
        })
        .collect();
    ids.sort();
    assert_eq!(ids, ["one", "three", "two"]);
}

#[test]
fn whole_set_flags_reject_paging_github_and_discovery_as_usage_errors() {
    let fixture = Fixture::new("whole-set-conflicts");
    for args in [
        &["issues", "--all", "--limit", "5"][..],
        &["issues", "--all", "--page", "2"],
        &["issues", "--all", "--group-by", "repo"],
        &["issues", "--all", "--new-since-last"],
        // A rollup counts issues, so --github needs a filter it can decide.
        &["issues", "--group-by", "repo", "--github"],
        &["issues", "--has-pr", "--group-by", "repo", "--github"],
        &["issues", "--group-by", "repo", "--new-since-last"],
        &["issues", "--group-by", "label"],
        &["issues", "--group-by", "repo", "--page", "2", "--offline"],
    ] {
        let out = fixture.run(args);
        assert_status(&out, 2);
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
    }
}

const BIG: &str = "org/big";

/// The synced unassigned scope with eight matching issues, five of which
/// are free on GitHub: `one` and `two` (both org/project#1), `three`, and
/// `free`. No status is cached for `unchecked`.
fn github_checked_scope(name: &str) -> Fixture {
    use wave_core::github::{GhIssueStatus, GhPr};

    const LONG: &str = "org/other-project-with-a-name-longer-than-forty";
    let row = |id: &str, repo: &str, number: u64, points: u32, multiplier: u32| {
        let mut row = unassigned_row(id, repo, points, json!(multiplier));
        row["gitHubIssueNumber"] = json!(number);
        row
    };
    let fixture = synced_unassigned_scope_with(
        name,
        vec![
            row("taken-pr", "org/project", 2, 400, 1),
            row("assigned", "org/project", 3, 50, 1),
            row("closed", LONG, 4, 60, 1),
            row("mention", BIG, 5, 1000, 1),
            row("free", BIG, 6, 70, 2),
            row("unchecked", BIG, 7, 80, 1),
        ],
    );
    let free = |repo: &str| GhIssueStatus::new(repo, "open", [], []);
    let mention = GhPr::new(
        format!("https://github.com/{BIG}/pull/8"),
        "open",
        true,
        Some(false),
    );
    for (repo, number, status) in [
        ("org/project", 1, free("org/project")),
        (LONG, 1, free(LONG)),
        (BIG, 6, free(BIG)),
        (
            "org/project",
            2,
            GhIssueStatus::new("org/project", "open", [], [closing_pr("org/project", 9)]),
        ),
        (
            "org/project",
            3,
            GhIssueStatus::new("org/project", "open", ["al".to_owned()], []),
        ),
        (LONG, 4, GhIssueStatus::new(LONG, "closed", [], [])),
        (BIG, 5, GhIssueStatus::new(BIG, "open", [], [mention])),
    ] {
        seed_github(&fixture, repo, number, &status);
    }
    fixture
}

fn ids(output: &Value) -> Vec<String> {
    let mut ids: Vec<_> = output["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

#[test]
fn github_decides_which_available_issues_are_listed_counted_and_paged() {
    let fixture = github_checked_scope("github-verify");
    seed_github(
        &fixture,
        BIG,
        7,
        &wave_core::github::GhIssueStatus::new(BIG, "open", [], []),
    );
    let run = |extra: &[&str]| {
        let mut args = vec!["issues", "--preset", "unassigned", "--github", "--offline"];
        args.extend(extra);
        fixture.run(&args)
    };
    let check = json!({
        "filtered": true, "scope": "matching", "issues": 9, "verified": 9, "taken": 4,
        "taken_by": { "closed": 1, "assignee": 1, "closing_pr": 1, "referencing_pr": 1 },
        "removed": 4, "missing": 0, "unverified": 0, "unchecked": 0,
        "drift": 4, "drift_by": { "assignee": 1, "pr": 2, "closed": 1, "applications": 0 },
    });

    // Wave lists nine issues as available; GitHub shows four of them taken.
    let listed = envelope(&run(&["--json"]), 0);
    assert_eq!(ids(&listed), ["free", "one", "three", "two", "unchecked"]);
    assert_eq!(listed["meta"]["partial"], false);
    assert_eq!(listed["meta"]["warnings"], json!([]));
    assert_eq!(listed["meta"]["github_check"], check);
    assert_eq!(
        listed["page"],
        json!({ "page": 1, "limit": 20, "total": 5, "pages": 1, "next_page": null })
    );
    for issue in listed["data"].as_array().unwrap() {
        assert_eq!(issue["github"]["available"], true, "{issue}");
        assert!(issue["github_as_of"].is_string());
    }

    // Pages are cut from what GitHub left, so none of them comes up short.
    let first = envelope(&run(&["--json", "--limit", "2", "--sort", "points"]), 0);
    assert_eq!(ids(&first), ["one", "three"]);
    assert_eq!(
        first["page"],
        json!({ "page": 1, "limit": 2, "total": 5, "pages": 3, "next_page": 2 })
    );
    let last = envelope(
        &run(&["--json", "--limit", "2", "--page", "3", "--sort", "points"]),
        0,
    );
    assert_eq!(ids(&last), ["free"]);
    assert_eq!(last["page"]["next_page"], Value::Null);

    // The 1,000-point issue is taken. Of the five free ones, 70 × 2
    // outranks 80 × 1 even though it appears on the last raw-points page.
    let weighted = envelope(
        &run(&[
            "--json", "--limit", "2", "--page", "2", "--sort", "weighted",
        ]),
        0,
    );
    assert_eq!(weighted["data"][0]["id"], "two");
    assert_eq!(weighted["data"][1]["id"], "free");
    assert_eq!(weighted["data"][1]["dwave_weighted_points"], 140);
    assert_eq!(weighted["data"][1]["github"]["available"], true);

    let human = run(&[]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 8, "{stdout}");
    assert!(
        lines[1..6]
            .iter()
            .all(|line| line.ends_with(" [GitHub: available]")),
        "{stdout}"
    );
    assert_eq!(lines[6], "Page 1 of 1 · 5 of 5 issue(s)");
    assert_eq!(
        lines[7],
        "GitHub: 9 of 9 matching issue(s) checked · 4 taken and left out (1 open PR, 1 PR mention, 1 assigned, 1 closed) · 4 out of date on Wave (1 assigned, 2 open PR, 1 closed)"
    );
    assert!(!String::from_utf8_lossy(&human.stderr).contains("Warning"));

    // The rollup counts the same five issues.
    let rollup = envelope(&run(&["--json", "--group-by", "repo"]), 0);
    assert_eq!(rollup["meta"]["github_check"], check);
    let groups: Vec<_> = rollup["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            (
                group["repo"].as_str().unwrap(),
                group["issues"].as_u64().unwrap(),
                group["points"].as_u64().unwrap(),
                group["weighted_points"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("org/project", 2, 600, 700),
            (BIG, 2, 150, 220),
            (
                "org/other-project-with-a-name-longer-than-forty",
                1,
                300,
                450
            ),
        ]
    );
    let human = run(&["--group-by", "repo"]);
    assert!(String::from_utf8_lossy(&human.stdout).ends_with(
        "3 repositories · 5 issues · drill in with: dwave issues --repo OWNER/REPO\n\
         GitHub: 9 of 9 matching issue(s) checked · 4 taken and left out (1 open PR, 1 PR mention, 1 assigned, 1 closed) · 4 out of date on Wave (1 assigned, 2 open PR, 1 closed)\n"
    ));
    assert!(!String::from_utf8_lossy(&human.stderr).contains("can lag"));

    // --all streams the verified set.
    let all = run(&["--all", "--ndjson"]);
    assert_status(&all, 0);
    let records: Vec<Value> = String::from_utf8_lossy(&all.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 5);
    for record in &records {
        assert_eq!(record["data"][0]["github"]["taken_by"], Value::Null);
        assert_eq!(record["page"]["total"], 5);
        assert_eq!(record["meta"]["github_check"]["removed"], 4);
    }
}

#[test]
fn github_leaves_out_issues_it_could_not_check_and_says_so() {
    let fixture = github_checked_scope("github-unverified");
    let args = ["issues", "--preset", "unassigned", "--github", "--offline"];
    let mut machine = args.to_vec();
    machine.push("--json");
    let listed = envelope(&fixture.run(&machine), 0);
    // `unchecked` has no cached status and --offline cannot fetch one.
    assert_eq!(ids(&listed), ["free", "one", "three", "two"]);
    assert_eq!(listed["meta"]["partial"], true);
    assert_eq!(
        listed["meta"]["warnings"],
        json!([
            "GitHub verified 8 of 9 matching issues; the 1 it could not check are not listed, see the other warnings",
            "no cached GitHub response in offline mode",
        ])
    );
    assert_eq!(listed["meta"]["github_check"]["unverified"], 1);
    assert_eq!(listed["meta"]["github_check"]["verified"], 8);
    assert_eq!(listed["page"]["total"], 4);
    assert_eq!(listed["page"]["total_exact"], false);

    let human = fixture.run(&args);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.ends_with(
            "Page 1 · 4 of 4 issue(s) confirmed so far\n\
             GitHub: 8 of 9 matching issue(s) checked · 4 taken and left out (1 open PR, 1 PR mention, 1 assigned, 1 closed) · 1 could not be checked and left out · 4 out of date on Wave (1 assigned, 2 open PR, 1 closed)\n"
        ),
        "{stdout}"
    );
    assert!(String::from_utf8_lossy(&human.stderr).contains("Partial results"));

    // The rollup never counts an unverified issue as available.
    let mut rollup = machine.clone();
    rollup.extend(["--group-by", "repo"]);
    let rollup = envelope(&fixture.run(&rollup), 0);
    assert_eq!(rollup["meta"]["partial"], true);
    let big = rollup["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["repo"] == BIG)
        .unwrap();
    assert_eq!(big["issues"], 1);
}

/// The synced unassigned scope with 129 matching issues, more than one
/// GitHub batch of 100: `org/bulk#1` to `#126` and the three base rows.
fn bulk_scope(name: &str) -> Fixture {
    let rows: Vec<_> = (1..=126)
        .map(|number| {
            let mut row = unassigned_row(&format!("bulk-{number:03}"), "org/bulk", 10, json!(1));
            row["gitHubIssueNumber"] = json!(number);
            row["updatedAt"] = json!(format!("2026-03-01T00:00:{:02}Z", number % 60));
            row
        })
        .collect();
    synced_unassigned_scope_with(name, rows)
}

#[test]
fn explain_budgets_for_the_github_checks_beyond_a_cached_page() {
    use wave_core::{
        engine::{Engine, EngineConfig, ListingOptions},
        filter::Filter,
        source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    };

    struct FirstPage;
    impl WaveSource for FirstPage {
        fn program(&self, slug: &str) -> anyhow::Result<Program> {
            Ok(json!({ "id": "stellar-id", "slug": slug }))
        }

        fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
            anyhow::bail!("fixture has no waves endpoint")
        }

        fn issues_page(
            &self,
            query: &RemoteQuery,
            cursor: Option<&str>,
        ) -> anyhow::Result<Page<Issue>> {
            assert_eq!(cursor, None);
            assert_eq!(query.limit, 21);
            let mut page = OpenIssues { count: 21 }.issues_page(query, cursor)?;
            page.total = Some(3800);
            page.next_cursor = Some("21".into());
            Ok(page)
        }

        fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
            anyhow::bail!("fixture has no single-issue endpoint")
        }
    }

    // A passthrough `issues --no-pr` holds one page plus a lookahead row.
    let fixture = Fixture::new("github-explain-prefix");
    Engine::new(&mut fixture.store(), &FirstPage, EngineConfig::default())
        .list(
            "stellar",
            &Filter {
                has_pr: Some(false),
                ..Filter::default()
            },
            ListingOptions::default(),
        )
        .unwrap();
    let explain = |extra: &[&str]| {
        fixture
            .command()
            .args(["issues", "--no-pr", "--github", "--explain"])
            .args(extra)
            .env("GITHUB_TOKEN", "fixture-token")
            .output()
            .unwrap()
    };
    // Even a verified page might have to check every candidate.
    for args in [&["--all", "--json"][..], &["--limit", "5", "--json"]] {
        let plan = envelope(&explain(args), 0);
        let next = &plan["data"]["next_run"];
        assert_eq!(next["requests"], 39);
        assert_eq!(next["github"]["requests"], 38);
        assert_eq!(next["github"]["issues"], 3800);
        assert_eq!(next["github"]["bound"], "at_most");
    }
    let human = explain(&["--all"]);
    assert_status(&human, 0);
    assert!(String::from_utf8_lossy(&human.stdout).contains("--max-requests 80"));

    // Offline, only those 21 cached rows are ever considered.
    let offline = envelope(&explain(&["--all", "--offline", "--json"]), 0);
    let next = &offline["data"]["next_run"];
    assert_eq!(next["requests"], 0);
    assert_eq!(next["github"]["requests"], 0);
    assert_eq!(next["github"]["issues"], 21);
}

#[test]
fn explain_counts_a_github_request_for_every_batch_with_a_stale_status() {
    use wave_core::github::{cache_status, GhIssueStatus};

    let fixture = bulk_scope("github-explain-batches");
    let all = fixture.run(&[
        "issues",
        "--preset",
        "unassigned",
        "--offline",
        "--all",
        "--json",
    ]);
    let all: Value = serde_json::from_slice(&all.stdout).unwrap();
    let rows = all["data"].as_array().unwrap();
    assert_eq!(rows.len(), 129);
    // Every status is cached, but the first and the last listed issue's
    // are past the TTL: one in each batch of 100 the run would send.
    let reference = |row: &Value| {
        let repo = row["repo"]["gitHubRepoFullName"]
            .as_str()
            .unwrap()
            .to_owned();
        (repo, row["gitHubIssueNumber"].as_u64().unwrap())
    };
    let stale = [reference(&rows[0]), reference(&rows[128])];
    let store = fixture.store();
    for row in rows {
        let (repo, number) = reference(row);
        let age = if stale.contains(&(repo.clone(), number)) {
            2
        } else {
            0
        };
        let as_of = Utc::now() - chrono::TimeDelta::hours(age);
        let free = GhIssueStatus::new(&repo, "open", [], []);
        cache_status(&store, &repo, number, Some(&free), as_of).unwrap();
    }
    drop(store);
    let mut explain = fixture.command();
    explain
        .args([
            "issues",
            "--preset",
            "unassigned",
            "--github",
            "--group-by",
            "repo",
        ])
        .args(["--explain", "--json"])
        .env_remove("GH_TOKEN")
        .env("GITHUB_TOKEN", "fixture-token");
    let plan = envelope(&explain.output().unwrap(), 0);
    let cost = &plan["data"]["next_run"]["github"];
    assert_eq!(
        (&cost["requests"], &cost["bound"]),
        (&json!(2), &json!("exact"))
    );
    assert_eq!(cost["issues"], 129);
}

#[test]
fn github_stops_checking_once_the_page_is_full_and_marks_the_total() {
    use wave_core::github::GhIssueStatus;

    let fixture = bulk_scope("github-early-stop");
    let free = GhIssueStatus::new("org/bulk", "open", [], []);
    let taken = GhIssueStatus::new("org/bulk", "open", [], [closing_pr("org/bulk", 900)]);
    let store = fixture.store();
    for number in 1..=126 {
        let status = if number % 2 == 0 { &taken } else { &free };
        wave_core::github::cache_status(&store, "org/bulk", number, Some(status), Utc::now())
            .unwrap();
    }
    drop(store);
    for repo in [
        "org/project",
        "org/other-project-with-a-name-longer-than-forty",
    ] {
        seed_github(&fixture, repo, 1, &GhIssueStatus::new(repo, "open", [], []));
    }

    let args = [
        "issues",
        "--preset",
        "unassigned",
        "--github",
        "--offline",
        "--limit",
        "5",
    ];
    let mut machine = args.to_vec();
    machine.push("--json");
    let page = envelope(&fixture.run(&machine), 0);
    assert_eq!(page["data"].as_array().unwrap().len(), 5);
    let check = &page["meta"]["github_check"];
    // The first batch of 100 held enough free issues for the page.
    assert_eq!(check["issues"], 129);
    assert_eq!(check["verified"], 100);
    assert_eq!(check["unchecked"], 29);
    assert_eq!(page["meta"]["partial"], false);
    assert_eq!(page["page"]["total_exact"], false);
    assert_eq!(page["page"]["next_page"], 2);
    let confirmed = page["page"]["total"].as_u64().unwrap();
    assert!((6..=100).contains(&confirmed), "{confirmed}");
    let human = fixture.run(&args);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains(&format!(
            "Page 1 · 5 of {confirmed} issue(s) confirmed so far · next: --page 2\n"
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("29 not checked yet (use --all or --group-by repo to check every match)"),
        "{stdout}"
    );

    // --all and --group-by check every match and report exact totals.
    let mut rollup = machine.clone();
    rollup.truncate(5);
    rollup.extend(["--json", "--group-by", "repo"]);
    let rollup = envelope(&fixture.run(&rollup), 0);
    assert_eq!(rollup["meta"]["github_check"]["verified"], 129);
    assert_eq!(rollup["meta"]["github_check"]["unchecked"], 0);
    assert_eq!(rollup["meta"]["github_check"]["removed"], 63);
    assert_eq!(rollup["meta"]["partial"], false);
    let bulk = &rollup["data"][0];
    assert_eq!(
        (&bulk["repo"], &bulk["issues"]),
        (&json!("org/bulk"), &json!(63))
    );
}

#[test]
fn explain_states_the_github_requests_without_making_any() {
    let fixture = github_checked_scope("github-explain");
    let explain = |extra: &[&str], token: Option<&str>| {
        let mut args = vec!["issues", "--preset", "unassigned", "--github", "--explain"];
        args.extend(extra);
        let mut command = fixture.command();
        command.args(&args).env_remove("GH_TOKEN");
        match token {
            Some(token) => command.env("GITHUB_TOKEN", token),
            // No token in the environment and no `gh` to ask for one.
            None => command
                .env_remove("GITHUB_TOKEN")
                .env("PATH", &fixture.root),
        };
        command.output().unwrap()
    };
    // Eight of the nine matching issues have a cached status.
    let plan = envelope(&explain(&["--json"], Some("fixture-token")), 0);
    assert_eq!(plan["data"]["all"], true);
    assert_eq!(plan["data"]["next_run"]["requests"], 0);
    assert_eq!(
        plan["data"]["next_run"]["github"],
        json!({
            "requests": 1, "bound": "at_most", "issues": 9, "cached": 7,
            "authenticated": true, "batch_size": 100,
        })
    );
    let human = explain(&[], Some("fixture-token"));
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("\nGitHub check: at most 1 request (9 issues to check, 7 of them cached; 100 issues per request)\n"),
        "{stdout}"
    );
    assert!(
        !format!("{stdout}{}", String::from_utf8_lossy(&human.stderr)).contains("fixture-token")
    );

    // A rollup checks every match, so its count is exact; offline it is 0.
    let rollup = envelope(
        &explain(&["--json", "--group-by", "repo"], Some("fixture-token")),
        0,
    );
    assert_eq!(rollup["data"]["next_run"]["github"]["bound"], "exact");
    let offline = envelope(&explain(&["--json", "--offline"], Some("fixture-token")), 0);
    assert_eq!(offline["data"]["next_run"]["github"]["requests"], 0);

    // Only the run finds the new issues: a page of them at most.
    let new = envelope(
        &explain(&["--json", "--new-since-last"], Some("fixture-token")),
        0,
    );
    assert_eq!(
        new["data"]["next_run"]["github"],
        json!({
            "requests": 1, "bound": "at_most", "issues": 20, "cached": 0,
            "authenticated": true, "batch_size": 100,
        })
    );

    // A resumed REST check may need only the last timeline page.
    let fallback = envelope(&explain(&["--json", "--group-by", "repo"], None), 0);
    assert_eq!(
        fallback["data"]["next_run"]["github"],
        json!({
            "requests": 2, "bound": "about", "issues": 9, "cached": 7,
            "authenticated": false, "batch_size": 100,
        })
    );
    // A page that fills early needs fewer, a long timeline more.
    let hint = "The estimate covers all matches. A page can stop after one extra confirmed issue.";
    let page = explain(&["--limit", "1"], None);
    assert_status(&page, 0);
    assert!(String::from_utf8_lossy(&page.stdout).contains(hint));
    let whole = explain(&["--all"], None);
    assert_status(&whole, 0);
    assert!(!String::from_utf8_lossy(&whole.stdout).contains(hint));
    let paged = envelope(&explain(&["--json"], None), 0);
    assert_eq!(paged["data"]["next_run"]["github"]["bound"], "about");
    assert_eq!(paged["data"]["next_run"]["github"]["requests"], 2);
    // Checking the whole set offline still costs exactly zero.
    let offline = envelope(&explain(&["--json", "--offline", "--all"], None), 0);
    assert_eq!(offline["data"]["next_run"]["github"]["bound"], "exact");
    assert_eq!(offline["data"]["next_run"]["github"]["requests"], 0);
    // Plans without --github are unchanged.
    let plain = envelope(
        &fixture.run(&["issues", "--preset", "unassigned", "--explain", "--json"]),
        0,
    );
    assert!(plain["data"]["next_run"].get("github").is_none());
}

#[test]
fn explain_group_by_reports_whole_set_cost_and_cache_state() {
    let fixture = synced_unassigned_scope("explain-group-by");
    let warm = envelope(
        &fixture.run(&[
            "issues",
            "--preset",
            "unassigned",
            "--group-by",
            "repo",
            "--explain",
            "--json",
        ]),
        0,
    );
    let plan = &warm["data"];
    assert_eq!(plan["mode"], "scoped_sync");
    assert_eq!(plan["all"], true);
    // The size of a full sync and the cost of the next run are separate.
    assert_eq!(plan["estimated_requests"], 1);
    assert_eq!(plan["estimated_issues"], 4);
    assert_eq!(plan["estimate_basis"], "scope");
    assert_eq!(plan["cached"], true);
    assert_eq!(plan["fresh"], true);
    assert_eq!(plan["next_sync"], "none");
    assert_eq!(
        plan["next_run"],
        json!({ "requests": 0, "bound": "exact", "program": 0, "repo_lookup": 0, "probe": 0, "pages": 0 })
    );
    assert!(plan.get("measured").is_none());
    assert!(plan.get("suggested_max_requests").is_none());
    assert_eq!(plan["max_requests"], 50);

    let human = fixture.run(&[
        "issues",
        "--preset",
        "unassigned",
        "--group-by",
        "repo",
        "--explain",
    ]);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    for line in [
        "Mode: scoped_sync",
        "Full sync size: 1 page (4 issues in scope; from this scope's last probe)",
        "Whole matching set: yes",
        "Cache: fresh",
        "Next run: 0 requests (cache is fresh)",
        "Request budget: 50 per run (--max-requests)",
    ] {
        assert!(
            stdout.lines().any(|actual| actual == line),
            "{line}: {stdout}"
        );
    }

    assert!(!stdout.contains("Estimated requests"), "{stdout}");
    assert!(!stdout.contains("Measured with"), "{stdout}");

    // A scope that was never synced has an unknown size. Offline, --explain
    // does not measure it (online it would send the probe) and says how to.
    let cold_args = [
        "issues",
        "--group-by",
        "repo",
        "--explain",
        "--offline",
        "--max-requests",
        "7",
    ];
    let mut cold_json = cold_args.to_vec();
    cold_json.push("--json");
    let cold = envelope(&fixture.run(&cold_json), 0);
    assert_eq!(cold["data"]["all"], true);
    assert_eq!(cold["data"]["cached"], false);
    assert_eq!(cold["data"]["fresh"], false);
    assert_eq!(cold["data"]["next_sync"], "none");
    assert_eq!(cold["data"]["max_requests"], 7);
    assert!(cold["data"]["estimated_requests"].is_null());
    assert!(cold["data"].get("estimate_basis").is_none());
    assert!(cold["data"].get("measured").is_none());
    assert_eq!(cold["data"]["next_run"]["requests"], 0);
    let human = fixture.run(&cold_args);
    assert_status(&human, 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    for line in [
        "Full sync size: unknown (not measured; --explain without --offline measures it with 1 probe request)",
        "Cache: empty",
        "Next run: 0 requests (offline: only the cache is read)",
    ] {
        assert!(
            stdout.lines().any(|actual| actual == line),
            "{line}: {stdout}"
        );
    }
    let sync = envelope(
        &fixture.run(&["sync", "--scope", "unassigned", "--explain", "--json"]),
        0,
    );
    assert_eq!(sync["data"]["all"], false);
    assert_eq!(sync["data"]["next_sync"], "none");
}

#[test]
fn cache_commands_inspect_without_initializing_and_rebuild_only_to_new_files() {
    let fixture = Fixture::new("doctor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fixture.root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let source = fixture.root.join("cache.db");
    let diagnose = || fixture.run(&["--offline", "--json", "cache", "doctor"]);
    assert_eq!(envelope(&diagnose(), 1)["data"]["status"], "missing");
    assert!(!source.exists());
    fixture.write_issue(3);
    let before = fs::read(&source).unwrap();
    assert_eq!(envelope(&diagnose(), 0)["data"]["status"], "healthy");
    let rebuild = || fixture.run(&["cache", "rebuild", "--to", "new.db", "--ndjson"]);
    let report = envelope(&rebuild(), 0);
    assert_eq!(report["meta"]["partial"], false);
    assert_eq!(fs::read(&source).unwrap(), before);
    let copy = fixture.root.join("new.db");
    let rebuilt = fs::read(&copy).unwrap();
    assert_status(&rebuild(), 1);
    assert_eq!(fs::read(&copy).unwrap(), rebuilt);
    assert_eq!(
        envelope(
            &fixture.run(&["--db", "new.db", "--json", "cache", "doctor"]),
            0
        )["data"]["status"],
        "healthy"
    );
    fs::write(&source, b"damaged fixture").unwrap();
    assert_eq!(envelope(&diagnose(), 1)["data"]["status"], "corrupt");
    assert_eq!(fs::read(&source).unwrap(), b"damaged fixture");
}

#[test]
fn applicant_bound_precedes_paging_and_grouping_and_retries_unknowns() {
    use wave_core::{applications::summarize, github::GhIssueStatus};
    let fixture = Fixture::new("applicant-limit");
    let run = |max: &str, extra: &[&str]| {
        let mut args = vec![
            "--offline",
            "--json",
            "issues",
            "--github",
            "--max-applicants",
            max,
        ];
        args.extend_from_slice(extra);
        fixture.run(&args)
    };
    let seed = |n, truncated, names: &[&str]| {
        let mut status = GhIssueStatus::new("org/project", "open", [], []);
        let applications = summarize(
            names.iter().enumerate().map(|(i, name)| {
                let date = format!("2026-02-01T0{i}:00:00Z").parse().unwrap();
                (Some(date), name.to_string())
            }),
            truncated,
        );
        status.applications = Some(Box::new(applications));
        seed_github(&fixture, "org/project", n, &status);
    };
    assert_status(
        &fixture.run(&["issues", "--offline", "--max-applicants", "0"]),
        2,
    );
    sync_open_issues(&fixture, 1);
    let new = &["--new-since-last"];
    assert_eq!(envelope(&run("0", new), 0)["data"], json!([]));
    sync_open_issues(&fixture, 5);
    seed(1, false, &["A", "a"]);
    seed(2, false, &[]);
    seed(3, true, &[]);
    seed(4, false, &[]);
    let page = envelope(&run("0", &["--limit", "1", "--page", "2"]), 0);
    assert_eq!(page["data"][0]["gitHubIssueNumber"], 4);
    let groups = envelope(&run("0", &["--group-by", "repo"]), 0);
    assert_eq!(groups["meta"]["partial"], true);
    assert_eq!(groups["page"]["total_exact"], false);
    assert_eq!(groups["data"][0]["issues"], 2);
    let first = envelope(&run("0", new), 10);
    assert_eq!(first["data"].as_array().unwrap().len(), 2);
    assert_eq!(first["meta"]["github_check"]["unverified"], 2);
    assert_eq!(envelope(&run("0", new), 1)["data"], json!([]));
    seed(3, false, &[]);
    seed(5, false, &["B"]);
    let retry = envelope(&run("0", new), 10);
    assert_eq!(retry["data"].as_array().unwrap().len(), 1);
    assert_eq!(retry["data"][0]["gitHubIssueNumber"], 3);
    assert_eq!(envelope(&run("0", new), 0)["data"], json!([]));
    let all = envelope(&run("1", &["--all", "--unassigned"]), 0);
    assert_eq!(all["data"].as_array().unwrap().len(), 5);
    let history = &all["data"][0]["github"]["applications"];
    assert_eq!(history["count"], 1);
    assert_eq!(history["first_at"], "2026-02-01T00:00:00Z");
    assert_eq!(history["latest_at"], "2026-02-01T01:00:00Z");
}

#[test]
fn wave_follow_up_requires_an_explicit_scope() {
    let fixture = Fixture::new("follow-up-scope");
    for flags in [
        &["applied", "--github"][..],
        &["applied", "--changes"],
        &["applied", "--reconcile"],
        &["applied", "--wave", "1", "--changes", "--reconcile"],
        &["repos", "--activity", "--wave", "current"],
        &["repos", "--repo", "org/project", "--activity"],
        &["repos", "--repo", "org/project", "--wave", "1"],
        &[
            "repos",
            "--repo",
            "org/project",
            "--wave",
            "1",
            "--activity",
            "--health",
        ],
    ] {
        let output = fixture
            .command()
            .arg("--offline")
            .args(flags)
            .output()
            .unwrap();
        assert_status(&output, 2);
        assert!(output.stdout.is_empty());
    }
    assert!(!fixture.root.join("cache.db").exists());
}

#[cfg(unix)]
#[test]
fn config_edits_follow_existing_file_links() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new("linked-config");
    let link = fixture.root.join("config.toml");
    symlink("settings.toml", &link).unwrap();
    // A dangling link must survive an unsuccessful edit.
    assert_status(&fixture.run(&["config", "set", "max_requests", "30"]), 1);
    assert!(link.is_symlink());
    fs::write(fixture.root.join("settings.toml"), "max_requests = 40\n").unwrap();
    assert_status(&fixture.run(&["config", "set", "max_requests", "30"]), 0);
    assert!(link.is_symlink());
    let out = fixture.run(&[
        "--config",
        "settings.toml",
        "config",
        "get",
        "max_requests",
        "--json",
    ]);
    assert_eq!(envelope(&out, 0)["data"]["value"], 30);
}

#[test]
fn issue_body_uses_the_same_description_as_classification() {
    let fixture = Fixture::new("description-only");
    fixture
        .store()
        .upsert_issue(
            &json!({
                "id": ISSUE_ID, "body": "   ", "description": "Please add unit tests."
            }),
            Utc::now(),
        )
        .unwrap();
    let out = fixture.run(&[
        "issue",
        "show",
        ISSUE_ID,
        "--offline",
        "--body",
        "--classify",
    ]);
    assert_status(&out, 0);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Description:\nPlease add unit tests."));
    assert!(text.contains("body: unit tests"));
}
