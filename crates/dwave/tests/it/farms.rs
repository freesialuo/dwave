//! `dwave repos` marks templated issue farms from the cached available-issue
//! scope, offline.

use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::{
    engine::{Engine, EngineConfig, ListingOptions, RepoOptions},
    filter::Filter,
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
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("farms-{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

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

fn json_ok(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let output: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(output["schema"], "dwave/v1");
    assert_eq!(output["meta"]["requests"], 0);
    output
}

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

    fn program_repos(&self, _: &str, _: &RepoQuery) -> anyhow::Result<Page<Value>> {
        let record = |name: &str, open: u64| {
            json!({
                "id": format!("program-repo-{name}"),
                "issueCount": open,
                "pointsRemaining": 5000,
                "repo": { "id": format!("{name}-id"), "gitHubRepoFullName": name },
            })
        };
        Ok(Page {
            data: vec![record("farm/tests", 90), record("org/diverse", 40)],
            total: Some(2),
            next_cursor: None,
        })
    }
}

fn issue(index: usize, repo: &str, author: &str, title: &str) -> Value {
    json!({
        "id": format!("issue-{index}"), "state": "open", "title": title,
        "gitHubAuthorLogin": author,
        "waveProgramId": "stellar-id", "updatedAt": "2026-02-20T00:00:00Z",
        "points": 100, "pointsMultiplier": 1,
        "prLink": null, "assignedApplicant": null, "assignees": [],
        "gitHubIssueNumber": index, "repo": { "id": format!("{repo}-id"), "gitHubRepoFullName": repo },
    })
}

/// Seeds the available-issue scope and the repository catalogue.
fn seeded(name: &str) -> Fixture {
    let mut issues = Vec::new();
    for index in 0..12 {
        issues.push(issue(
            index,
            "farm/tests",
            "template-author",
            &format!("Pin `case_{index}` boundary behaviour"),
        ));
    }
    let titles = [
        "Improve empty-state handling",
        "Add dark mode toggle",
        "Fix crash when wallet disconnects",
        "Write integration tests for the indexer",
        "Support multiple currencies in invoices",
        "Refactor storage layer",
        "Document the deployment process",
        "Add pagination to the activity feed",
        "Localise error messages",
        "Speed up cold start",
    ];
    for (offset, title) in titles.iter().enumerate() {
        issues.push(issue(
            100 + offset,
            "org/diverse",
            &format!("author-{}", offset % 5),
            title,
        ));
    }
    let fixture = Fixture::new(name);
    let mut store = fixture.store();
    let source = Source(issues);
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
    engine
        .ranked_repos("stellar", &RepoOptions::default())
        .unwrap();
    fixture
}

#[test]
fn repos_mark_templated_issue_farms_for_humans_and_machines() {
    let fixture = seeded("repos-farms");

    let listing = json_ok(&fixture.run(&["repos", "--offline", "--json"]));
    let data = listing["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    let farm = &data[0]["dwave_authorship"];
    assert_eq!(data[0]["repo"]["gitHubRepoFullName"], "farm/tests");
    assert_eq!(farm["issues"], 12);
    assert_eq!(farm["top_author"], "template-author");
    assert_eq!(farm["top_author_issues"], 12);
    assert_eq!(farm["top_author_share"], 1.0);
    assert_eq!(farm["authors"], 1);
    assert_eq!(farm["similar_titles"], 12);
    assert_eq!(farm["similar_share"], 1.0);
    assert!(farm["sample_title"]
        .as_str()
        .unwrap()
        .starts_with("Pin `case_"));
    assert_eq!(farm["farm"], true);
    let diverse = &data[1]["dwave_authorship"];
    assert_eq!(diverse["authors"], 5);
    assert_eq!(diverse["farm"], false);
    // The availability join is unchanged.
    assert_eq!(data[0]["dwave_available"]["issues"], 12);

    let human = fixture.run(&["repos", "--offline"]);
    assert_eq!(human.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&human.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[1].starts_with("farm/tests"), "{stdout}");
    assert!(
        lines[2].starts_with("  ^ FARM  12/12 by template-author (100%) · 12/12 similar titles (100%), e.g. \"Pin `case_"),
        "{stdout}"
    );
    assert!(lines[3].starts_with("org/diverse"), "{stdout}");
    assert_eq!(stdout.matches("FARM").count(), 1, "{stdout}");

    // The health table marks the farm the same way.
    let health = fixture.run(&["repos", "--offline", "--health"]);
    assert_eq!(health.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&health.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines[1].starts_with("farm/tests"), "{stdout}");
    assert!(
        lines[2].starts_with("  ^ FARM  12/12 by template-author"),
        "{stdout}"
    );
    assert!(lines[3].starts_with("org/diverse"), "{stdout}");
    assert_eq!(stdout.matches("FARM").count(), 1, "{stdout}");

    let hidden = json_ok(&fixture.run(&["repos", "--offline", "--hide-farms", "--json"]));
    let names: Vec<_> = hidden["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["repo"]["gitHubRepoFullName"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["org/diverse"]);
    assert_eq!(hidden["page"]["total"], 1);
}

#[test]
fn hide_farms_without_the_synced_scope_warns_and_keeps_every_repository() {
    let fixture = Fixture::new("repos-farms-unsynced");
    {
        let mut store = fixture.store();
        Engine::new(&mut store, &Source(Vec::new()), EngineConfig::default())
            .ranked_repos("stellar", &RepoOptions::default())
            .unwrap();
    }
    let listing = json_ok(&fixture.run(&["repos", "--offline", "--hide-farms", "--json"]));
    let data = listing["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    assert!(data
        .iter()
        .all(|record| record.get("dwave_authorship") == Some(&Value::Null)));
    let warnings = listing["meta"]["warnings"].to_string();
    assert!(
        warnings.contains("issue farms are not hidden"),
        "{warnings}"
    );
}
