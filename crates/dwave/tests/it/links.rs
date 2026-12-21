use anyhow::{bail, Result};
use chrono::Utc;
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::{
    engine::{Engine, EngineConfig, Freshness, ListingOptions},
    filter::Filter,
    github::{cache_status, GhIssueStatus},
    source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    store::Store,
};

const ISSUE_ID: &str = "a20c6508-701d-44b4-af3b-8f2055cd58de";
const OTHER_ID: &str = "c7361811-9a97-4d99-91dd-6d3207ffc167";
const PROGRAM_SLUG: &str = "test-chain";
const STALE_SLUG: &str = "old-test-chain";
const PROGRAM_ID: &str = "test-chain-id";
const WAVE_URL: &str =
    "https://www.drips.network/wave/test-chain/issues/a20c6508-701d-44b4-af3b-8f2055cd58de";

struct Source(Vec<Value>);

impl WaveSource for Source {
    fn program(&self, slug: &str) -> Result<Program> {
        let (id, confirmed_slug) = match slug {
            PROGRAM_SLUG | STALE_SLUG => (PROGRAM_ID, PROGRAM_SLUG),
            _ => ("stellar-id", slug),
        };
        Ok(json!({ "id": id, "slug": confirmed_slug }))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Wave>> {
        bail!("fixture has no waves endpoint")
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Issue>> {
        assert_eq!(query.program_id, PROGRAM_ID);
        assert_eq!(cursor, None);
        Ok(Page {
            data: self.0.clone(),
            total: Some(self.0.len() as u64),
            next_cursor: None,
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Issue>> {
        bail!("fixture has no single-issue endpoint")
    }
}

fn issue(id: &str, number: u64) -> Value {
    json!({
        "id": id,
        "waveProgramId": PROGRAM_ID,
        "title": format!("Issue {number}"),
        "state": "open",
        "gitHubIssueNumber": number,
        "repo": { "gitHubRepoFullName": "org/project" },
        "wave_url": "https://example.com/untrusted",
        "apply_url": "https://example.com/untrusted/apply",
    })
}

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("links-{name}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn store(&self) -> Store {
        Store::open(self.0.join("cache.db")).unwrap()
    }

    fn run(&self, args: &[&str], program: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.0)
            .env("DWAVE_CONFIG", self.0.join("config.toml"))
            .env("DWAVE_DB", self.0.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.0)
            .args(args)
            .args(["--program", program, "--offline"])
            .output()
            .unwrap()
    }

    fn records(&self, args: &[&str], program: &str) -> Vec<Value> {
        let output = self.run(args, program);
        assert_status(&output, 0);
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let envelope: Value = serde_json::from_str(line).unwrap();
                assert_eq!(envelope["schema"], "dwave/v1");
                assert_eq!(envelope["meta"]["requests"], 0);
                envelope
            })
            .collect()
    }
}

fn assert_status(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn assert_links(row: &Value) {
    assert_eq!(row["wave_url"], WAVE_URL);
    assert_eq!(row["apply_url"], format!("{WAVE_URL}/apply"));
}

fn assert_no_links(row: &Value) {
    assert!(row.is_object(), "{row}");
    assert!(row.get("wave_url").is_none(), "{row}");
    assert!(row.get("apply_url").is_none(), "{row}");
}

#[test]
fn issue_show_links_only_to_a_verified_program_offline() -> Result<()> {
    let fixture = Fixture::new("show");
    let mut row = issue(ISSUE_ID, 77);
    row["state"] = json!("closed");
    fixture.store().upsert_issue(&row, Utc::now())?;

    // A UUID can be resolved without a program in the cache.
    let uncached = fixture.records(&["issue", "show", ISSUE_ID, "--json"], PROGRAM_SLUG);
    assert_no_links(&uncached[0]["data"]);
    let output = fixture.run(&["issue", "show", ISSUE_ID], PROGRAM_SLUG);
    assert_status(&output, 0);
    let cold_human = String::from_utf8_lossy(&output.stdout);
    assert!(
        !cold_human.contains("https://www.drips.network/"),
        "{cold_human}"
    );

    let mut store = fixture.store();
    let source = Source(Vec::new());
    let mut engine = Engine::new(&mut store, &source, EngineConfig::default());
    for slug in [PROGRAM_SLUG, "stellar", STALE_SLUG] {
        engine.program(slug, Freshness::Default)?;
    }

    let uppercase_id = ISSUE_ID.to_ascii_uppercase();
    let github_url = "https://github.com/Org/Project/issues/77?from=search#issuecomment-1";
    for reference in [uppercase_id.as_str(), "Org/Project#77", github_url] {
        for format in ["--json", "--ndjson"] {
            let records = fixture.records(&["issue", "show", reference, format], "Test-Chain");
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["data"]["id"], ISSUE_ID);
            assert_links(&records[0]["data"]);
        }
    }

    let output = fixture.run(&["issue", "show", github_url], PROGRAM_SLUG);
    assert_status(&output, 0);
    let human = String::from_utf8_lossy(&output.stdout);
    assert!(
        human.contains(&format!("Wave issue: {WAVE_URL}")),
        "{human}"
    );
    assert!(
        human.contains("Application unavailable: issue is closed"),
        "{human}"
    );
    assert!(
        cold_human.contains("Application unavailable: issue is closed"),
        "{cold_human}"
    );
    assert!(!human.contains("/apply"), "{human}");
    assert!(human.contains("GitHub issue: https://github.com/org/project/issues/77"));

    for program in ["stellar", STALE_SLUG] {
        let other = fixture.records(&["issue", "show", ISSUE_ID, "--json"], program);
        assert_eq!(other[0]["data"]["id"], ISSUE_ID);
        assert_no_links(&other[0]["data"]);
    }
    Ok(())
}

#[test]
fn issue_show_blocks_a_settled_issue_even_when_github_is_open() -> Result<()> {
    let fixture = Fixture::new("settled");
    let mut store = fixture.store();
    Engine::new(&mut store, &Source(Vec::new()), EngineConfig::default())
        .program(PROGRAM_SLUG, Freshness::Default)?;
    let mut row = issue(ISSUE_ID, 77);
    row["pointsEarned"] = json!(0);
    store.upsert_issue(&row, Utc::now())?;
    cache_status(
        &store,
        "org/project",
        77,
        Some(&GhIssueStatus::new("org/project", "open", [], [])),
        Utc::now(),
    )?;

    for format in ["--json", "--ndjson"] {
        let records = fixture.records(
            &["issue", "show", ISSUE_ID, "--github", format],
            PROGRAM_SLUG,
        );
        let data = &records[0]["data"];
        assert_eq!(data["github"]["available"], true);
        assert_links(data);
    }
    let output = fixture.run(&["issue", "show", ISSUE_ID, "--github"], PROGRAM_SLUG);
    assert_status(&output, 0);
    let human = String::from_utf8_lossy(&output.stdout);
    assert!(
        human.contains(&format!("Wave issue: {WAVE_URL}")),
        "{human}"
    );
    assert!(
        human.contains("Application unavailable: Wave records completion or settlement"),
        "{human}"
    );
    assert!(!human.contains("/apply"), "{human}");
    Ok(())
}

#[test]
fn issue_show_blocks_an_issue_closed_on_github() -> Result<()> {
    let fixture = Fixture::new("github-closed");
    let mut store = fixture.store();
    Engine::new(&mut store, &Source(Vec::new()), EngineConfig::default())
        .program(PROGRAM_SLUG, Freshness::Default)?;
    store.upsert_issue(&issue(ISSUE_ID, 77), Utc::now())?;
    cache_status(
        &store,
        "org/project",
        77,
        Some(&GhIssueStatus::new("org/project", "closed", [], [])),
        Utc::now(),
    )?;

    let output = fixture.run(&["issue", "show", ISSUE_ID, "--github"], PROGRAM_SLUG);
    assert_status(&output, 0);
    let human = String::from_utf8_lossy(&output.stdout);
    assert!(
        human.contains(&format!("Wave issue: {WAVE_URL}")),
        "{human}"
    );
    assert!(
        human.contains("Application unavailable: issue is closed"),
        "{human}"
    );
    assert!(!human.contains("/apply"), "{human}");
    Ok(())
}

#[test]
fn issue_show_labels_the_form_neutrally_without_a_confirmed_blocker() -> Result<()> {
    let fixture = Fixture::new("form");
    let mut store = fixture.store();
    Engine::new(&mut store, &Source(Vec::new()), EngineConfig::default())
        .program(PROGRAM_SLUG, Freshness::Default)?;
    let open = issue(ISSUE_ID, 77);
    let mut ambiguous = open.clone();
    ambiguous["completedAt"] = json!("unknown");
    ambiguous["resolvedInWave"] = json!({ "status": "unknown" });
    ambiguous["pointsEarned"] = json!("0");

    for row in [open, ambiguous] {
        store.upsert_issue(&row, Utc::now())?;
        let output = fixture.run(&["issue", "show", ISSUE_ID], PROGRAM_SLUG);
        assert_status(&output, 0);
        let human = String::from_utf8_lossy(&output.stdout);
        assert!(
            human.contains(&format!("Application form: {WAVE_URL}/apply")),
            "{human}"
        );
        assert!(!human.contains("Application unavailable"), "{human}");
    }
    Ok(())
}

#[test]
fn list_links_match_verified_issue_rows_and_leave_groups_unchanged() -> Result<()> {
    let fixture = Fixture::new("list");
    let mut unproven = issue(OTHER_ID, 79);
    unproven["waveProgramId"] = Value::Null;
    let source = Source(vec![
        issue(ISSUE_ID, 77),
        issue("malformed-id", 78),
        unproven,
    ]);
    Engine::new(&mut fixture.store(), &source, EngineConfig::default()).list(
        PROGRAM_SLUG,
        &Filter::default(),
        ListingOptions {
            full: true,
            ..ListingOptions::default()
        },
    )?;

    let assert_rows = |rows: Vec<&Value>| {
        assert_eq!(rows.len(), 3, "{rows:?}");
        for (id, links_expected) in [(ISSUE_ID, true), ("malformed-id", false), (OTHER_ID, false)] {
            let row = rows.iter().find(|row| row["id"] == id).unwrap();
            if links_expected {
                assert_links(row);
            } else {
                assert_no_links(row);
            }
        }
    };
    let json = fixture.records(&["issues", "--json"], "Test-Chain");
    assert_rows(json[0]["data"].as_array().unwrap().iter().collect());

    let ndjson = fixture.records(&["issues", "--all", "--ndjson"], "Test-Chain");
    assert_rows(
        ndjson
            .iter()
            .map(|record| {
                let rows = record["data"].as_array().unwrap();
                assert_eq!(rows.len(), 1);
                &rows[0]
            })
            .collect(),
    );

    let groups = fixture.records(&["issues", "--group-by", "repo", "--json"], PROGRAM_SLUG);
    let groups = groups[0]["data"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_no_links(&groups[0]);
    Ok(())
}

#[test]
fn stale_uuid_and_github_mappings_never_emit_links() -> Result<()> {
    let fixture = Fixture::new("stale");
    let mut store = fixture.store();
    Engine::new(&mut store, &Source(Vec::new()), EngineConfig::default())
        .program(PROGRAM_SLUG, Freshness::Default)?;
    let mut row = issue(ISSUE_ID, 77);
    store.upsert_issue(&row, Utc::now())?;

    // The indexed GitHub number survives a refresh that omits it.
    row["gitHubIssueNumber"] = Value::Null;
    store.upsert_issue(&row, Utc::now())?;
    let github = fixture.run(&["issue", "show", "org/project#77", "--json"], PROGRAM_SLUG);
    assert_status(&github, 1);
    assert!(github.stdout.is_empty());

    store.set_issue_missing(ISSUE_ID, Utc::now())?;
    let uuid = fixture.run(&["issue", "show", ISSUE_ID, "--json"], PROGRAM_SLUG);
    assert_status(&uuid, 1);
    assert!(uuid.stdout.is_empty());
    Ok(())
}
