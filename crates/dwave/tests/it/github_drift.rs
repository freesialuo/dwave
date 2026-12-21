//! `--github` surfaces Drips applicants (from GitHub comments) and the
//! places where GitHub disagrees with Wave. Every run is offline: GitHub
//! statuses are seeded into the cache as a check would have stored them.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::{
    applications::GhApplications,
    engine::{Engine, EngineConfig, ListingOptions},
    filter::Filter,
    github::{cache_status, GhIssueStatus},
    source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    store::Store,
};

const ISSUE_ID: &str = "c1771015-3300-426d-a6e1-608ac2cab9f3";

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
            "github_drift-{name}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.root)
            .env("DWAVE_CONFIG", self.root.join("config.toml"))
            .env("DWAVE_DB", self.root.join("cache.db"))
            // Never the machine's GitHub credentials.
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

    fn seed(&self, status: &GhIssueStatus) {
        cache_status(&self.store(), "org/project", 77, Some(status), Utc::now()).unwrap();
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

fn stdout(out: &Output, code: i32) -> String {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// One open issue that Wave shows as free: no assignee, no PR, and no
/// pending applications.
fn wave_issue() -> Value {
    json!({
        "id": ISSUE_ID, "waveProgramId": "stellar-id", "state": "open",
        "title": "Free on Wave", "points": 100, "updatedAt": "2026-12-15T00:00:00Z",
        "pendingApplicationsCount": 0, "assignees": [], "assignedApplicant": null,
        "prLink": null, "gitHubIssueNumber": 77,
        "repo": { "gitHubRepoFullName": "org/project" },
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
        Ok(Page {
            data: vec![wave_issue()],
            total: Some(1),
            next_cursor: None,
        })
    }

    fn issue(&self, _: &str) -> anyhow::Result<Option<Issue>> {
        anyhow::bail!("fixture has no single-issue endpoint")
    }
}

fn applied(applicants: &[&str], latest: &str) -> GhIssueStatus {
    GhIssueStatus {
        applications: Some(Box::new(GhApplications {
            count: applicants.len() as u64,
            applicants: applicants.iter().map(|login| (*login).to_owned()).collect(),
            first_at: None,
            latest_at: Some(latest.parse::<DateTime<Utc>>().unwrap()),
            truncated: false,
        })),
        ..GhIssueStatus::new("org/project", "open", [], [])
    }
}

#[test]
fn github_applicants_and_wave_drift_reach_json_and_human_output() {
    let fixture = Fixture::new("github-drift");
    {
        let mut store = fixture.store();
        Engine::new(&mut store, &Source, EngineConfig::default())
            .list("stellar", &Filter::default(), ListingOptions::default())
            .unwrap();
    }
    fixture.seed(&applied(&["alice", "bob"], "2026-12-16T07:00:00Z"));

    // Applicants do not take the issue: a listing of free issues keeps it.
    let listed = envelope(
        &fixture.run(&["issues", "--no-pr", "--github", "--offline", "--json"]),
        0,
    );
    let row = &listed["data"][0];
    assert_eq!(row["id"], ISSUE_ID);
    assert_eq!(row["github"]["available"], true);
    assert_eq!(
        row["github"]["applications"],
        json!({"count": 2, "applicants": ["alice", "bob"], "latest_at": "2026-12-16T07:00:00Z"})
    );
    assert_eq!(row["github_drift"], json!(["applications"]));
    let check = &listed["meta"]["github_check"];
    assert_eq!(check["drift"], 1);
    assert_eq!(
        check["drift_by"],
        json!({"assignee": 0, "pr": 0, "closed": 0, "applications": 1})
    );

    let human = stdout(
        &fixture.run(&["issues", "--no-pr", "--github", "--offline"]),
        0,
    );
    assert!(
        human.contains(" Free on Wave [GitHub: available · 2 applicants]\n"),
        "{human}"
    );
    assert!(
        human.ends_with(
            "GitHub: 1 of 1 matching issue(s) checked · none taken · 1 out of date on Wave (1 with applicants)\n"
        ),
        "{human}"
    );

    // GitHub has since assigned the issue, closed it, and linked a PR.
    let pull = wave_core::github::GhPr::new(
        "https://github.com/org/project/pull/91",
        "open",
        false,
        Some(true),
    );
    fixture.seed(&GhIssueStatus::new(
        "org/project",
        "closed",
        ["dana".to_owned()],
        [pull],
    ));
    let shown = envelope(
        &fixture.run(&["issue", "show", ISSUE_ID, "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(
        shown["data"]["github_drift"],
        json!(["assignee", "pr", "closed"])
    );
    // A status that did not read comments carries no applications.
    assert!(shown["data"]["github"].get("applications").is_none());
    let human = stdout(
        &fixture.run(&["issue", "show", ISSUE_ID, "--github", "--offline"]),
        0,
    );
    assert!(
        human.contains(
            "GitHub disagrees with Wave: assigned on GitHub, unassigned on Wave; open PR on GitHub, no Wave PR link; closed on GitHub, open on Wave\n"
        ),
        "{human}"
    );
    assert!(!human.contains("GitHub applicants"), "{human}");
}

#[test]
fn a_new_application_is_a_github_change_for_watch() {
    let fixture = Fixture::new("github-drift-watch");
    fixture
        .store()
        .upsert_issue(&wave_issue(), Utc::now())
        .unwrap();
    envelope(
        &fixture.run(&["watch", "add", ISSUE_ID, "--offline", "--json"]),
        0,
    );
    fixture.seed(&applied(&["alice"], "2026-12-15T08:00:00Z"));
    let baseline = envelope(
        &fixture.run(&["watch", "check", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(baseline["data"], json!([]));

    // An application arrives after the Wave data was downloaded.
    fixture.seed(&applied(&["alice", "carol"], "2026-12-16T09:00:00Z"));
    let changed = fixture.run(&["watch", "check", "--github", "--offline"]);
    let text = stdout(&changed, 10);
    assert!(
        text.trim_end().ends_with(
            "github changed  open; no assignee; no PR; 1 applicant; available on GitHub → open; no assignee; no PR; 2 applicants; available on GitHub"
        ),
        "{text}"
    );
    let log = envelope(&fixture.run(&["watch", "log", ISSUE_ID, "--json"]), 0);
    let change = &log["data"][0]["changes"][0];
    assert_eq!(change["type"], "github_changed");
    assert_eq!(
        change["to"]["applications"]["applicants"],
        json!(["alice", "carol"])
    );

    // Nothing new: the same applications are no change.
    let again = envelope(
        &fixture.run(&["watch", "check", "--github", "--offline", "--json"]),
        0,
    );
    assert_eq!(again["data"], json!([]));
}
