//! `dwave issues --repo` for a repository that Wave's repository listing
//! misses but whose issues are cached. Offline, so no test reaches the
//! network.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::engine::{Engine, EngineConfig, ListingOptions, RepoOptions};
use wave_core::filter::Filter;
use wave_core::source::{Issue, Page, Program, RemoteQuery, RepoQuery, Wave, WaveSource};
use wave_core::store::Store;

const PROGRAM_ID: &str = "stellar-id";

/// `org/alpha` holds #1; `org/hidden` holds #4 and #5, but the program's
/// repository listing, complete by its own count, lists only `org/alpha`.
struct Source;

fn issue(repo: &str, repo_id: &str, number: u64) -> Value {
    json!({
        "id": format!("{repo_id}-{number}"), "waveProgramId": PROGRAM_ID,
        "title": format!("Issue {number}"), "state": "open", "points": 100,
        "pendingApplicationsCount": 0, "assignedApplicant": null, "prLink": null,
        "gitHubIssueNumber": number, "updatedAt": "2026-12-01T00:00:00Z",
        "repo": { "id": repo_id, "gitHubRepoFullName": repo },
    })
}

impl WaveSource for Source {
    fn program(&self, slug: &str) -> Result<Program> {
        Ok(json!({ "id": PROGRAM_ID, "slug": slug }))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Wave>> {
        bail!("fixture has no waves endpoint")
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Issue>> {
        assert_eq!(cursor, None);
        assert_eq!(query.repo_id, None, "the seed lists the whole program");
        let data = vec![
            issue("org/alpha", "alpha-id", 1),
            issue("org/hidden", "hidden-id", 4),
            issue("org/hidden", "hidden-id", 5),
        ];
        Ok(Page {
            total: Some(data.len() as u64),
            data,
            next_cursor: None,
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Issue>> {
        bail!("fixture has no single-issue endpoint")
    }

    fn program_repos(&self, _: &str, _: &RepoQuery) -> Result<Page<Value>> {
        Ok(Page {
            data: vec![json!({
                "id": "record-alpha", "issueCount": 1,
                "repo": { "id": "alpha-id", "gitHubRepoFullName": "org/alpha" },
            })],
            total: Some(1),
            next_cursor: None,
        })
    }
}

fn root(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "repo_resolution-{name}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

fn run(root: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dwave"))
        .current_dir(root)
        .env("DWAVE_CONFIG", root.join("config.toml"))
        .env("DWAVE_DB", root.join("cache.db"))
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env("PATH", root)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cached_issues_outweigh_a_catalogue_that_misses_their_repository() -> Result<()> {
    let root = root("repo-resolution-offline");
    {
        let mut store = Store::open(root.join("cache.db"))?;
        let all = ListingOptions {
            all: true,
            ..ListingOptions::default()
        };
        Engine::new(&mut store, &Source, EngineConfig::default()).list(
            "stellar",
            &Filter::default(),
            all,
        )?;
        let catalogue = Engine::new(&mut store, &Source, EngineConfig::default())
            .ranked_repos("stellar", &RepoOptions::default())?;
        assert!(catalogue.total_exact, "the seeded catalogue is complete");
    }

    let output = run(
        &root,
        &["issues", "--repo", "org/hidden", "--offline", "--json"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.contains("not in the Wave program") && !stderr.contains("not in the Wave program"),
        "stdout={stdout}; stderr={stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}; stderr={stderr}"
    );
    let envelope: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(envelope["meta"]["requests"], 0);
    let rows = envelope["data"].as_array().expect("issue rows");
    let mut numbers: Vec<u64> = rows
        .iter()
        .map(|row| {
            assert_eq!(row["repo"]["gitHubRepoFullName"], "org/hidden", "{row}");
            row["gitHubIssueNumber"].as_u64().unwrap()
        })
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, [4, 5], "{envelope}");

    let human = run(&root, &["issues", "--repo", "org/hidden", "--offline"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&human.stdout),
        String::from_utf8_lossy(&human.stderr)
    );
    assert_eq!(human.status.code(), Some(0), "{text}");
    assert!(!text.contains("not in the Wave program"), "{text}");
    Ok(())
}
