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
            .join(format!("{name}-{}-{unique}", std::process::id()));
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
struct Source;

fn wave_row(number: u64) -> Value {
    json!({
        "id": format!("wave-issue-{number}"), "state": "open", "title": format!("Issue {number}"),
        "waveProgramId": "stellar-id", "updatedAt": format!("2026-12-0{number}T00:00:00Z"),
        "points": 100 * number, "prLink": null, "assignedApplicant": null, "assignees": [],
        "gitHubIssueNumber": number,
        "repo": { "id": "project-id", "gitHubRepoFullName": "org/project" },
    })
}

impl WaveSource for Source {
    fn program(&self, slug: &str) -> anyhow::Result<Program> {
        Ok(json!({ "id": "stellar-id", "slug": slug }))
    }

    fn waves(&self, _: &str, _: u32) -> anyhow::Result<Vec<Wave>> {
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
    let mut engine = Engine::new(&mut store, &Source, EngineConfig::default());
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
    assert_eq!(first["applied_at"], "2026-12-05T10:00:00Z");
    assert_eq!(rows[1]["status"], "assigned");
    assert_eq!(rows[2]["status"], "closed");
    assert_eq!(rows[2]["wave_id"], Value::Null);
    assert_eq!(first["wave_lookup"], "cached");
    assert_eq!(rows[2]["wave_lookup"], "skipped_offline");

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
        json!({"org": "org", "applications": 2, "pending": 1, "assigned": 1, "closed": 0})
    );
    assert_eq!(summary["window"], Value::Null);
    assert_eq!(out["meta"]["partial"], false);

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
    assert!(stdout.contains("1 pending (Drips limit 15)"), "{stdout}");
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
fn applied_warns_at_the_drips_limits() {
    let fixture = Fixture::new("applied-limits");
    let store = fixture.store();
    let now = Utc::now();
    let mut apps: Vec<_> = (1..=15)
        .map(|n| application("busy/repo", n, "open", &[]))
        .collect();
    apps.extend((16..=19).map(|n| application("full/repo", n, "open", &[LOGIN])));
    cache_applications(&store, LOGIN, &apps, now).unwrap();
    for app in &apps {
        let at = now - TimeDelta::days(1);
        cache_comment_check(&store, LOGIN, &app.repo, app.number, Some(at), now).unwrap();
    }
    drop(store);
    let out = envelope(
        &fixture.run(&[
            "--offline",
            "--json",
            "applied",
            "--user",
            LOGIN,
            "--since",
            "7d",
        ]),
        0,
    );
    let warnings: Vec<_> = out["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning.as_str().unwrap())
        .collect();
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("15 pending applications") && w.contains("limit of 15")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("full: 4 issues assigned to you reach")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("busy: 0 assigned and 15 pending")),
        "{warnings:?}"
    );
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
    let lookup = Engine::new(&mut store, &Source, EngineConfig::default())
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
