use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use wave_core::{
    engine::{Engine, EngineConfig, ListingOptions},
    filter::Filter,
    source::{Issue, Page, Program, RemoteQuery, Wave, WaveSource},
    store::Store,
};

const IDS: [&str; 3] = [
    "25386c08-52fc-4a7d-87ee-44e31e1ed70d",
    "d8a688d8-0d59-49e7-a6a0-f9b85eddd273",
    "273cb54c-3f61-42d0-87b6-34045d3d92b5",
];

struct Source(Vec<Value>);

impl WaveSource for Source {
    fn program(&self, slug: &str) -> Result<Program> {
        Ok(json!({"id": "stellar-id", "slug": slug}))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Wave>> {
        bail!("fixture has no waves endpoint")
    }

    fn issues_page(&self, query: &RemoteQuery, cursor: Option<&str>) -> Result<Page<Issue>> {
        let offset: usize = cursor.unwrap_or("0").parse()?;
        let end = (offset + query.limit as usize).min(self.0.len());
        Ok(Page {
            data: self.0[offset..end].to_vec(),
            total: Some(self.0.len() as u64),
            next_cursor: (end < self.0.len()).then(|| end.to_string()),
        })
    }

    fn issue(&self, _: &str) -> Result<Option<Issue>> {
        bail!("fixture has no single-issue endpoint")
    }
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Result<Self> {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("classify-{}-{unique}", std::process::id()));
        fs::create_dir_all(&root)?;
        let mut store = Store::open(root.join("cache.db"))?;
        let mut rows = vec![
            json!({
                "title": "Change the Soroban contract",
                "labels": [{"name": "area: Frontend"}],
                "body": "Add unit tests for the change."
            }),
            json!({
                "title": "Update the README",
                "body": "Document how to connect using Freighter."
            }),
            json!({
                "title": "Rename testnet contest settings",
                "labels": [null, {"color": "ffffff"}, "enhancement"],
                "body": null
            }),
        ];
        for (index, row) in rows.iter_mut().enumerate() {
            row["id"] = json!(IDS[index]);
            row["state"] = json!("open");
            row["waveProgramId"] = json!("stellar-id");
            row["gitHubIssueNumber"] = json!(index + 1);
            row["updatedAt"] = json!(format!("2026-02-2{}T00:00:00Z", IDS.len() - index));
            // Each issue is in the same repository, whose name contains category terms.
            row["repo"] = json!({"gitHubRepoFullName": "org/soroban-docs"});
        }
        Engine::new(&mut store, &Source(rows), EngineConfig::default()).list(
            "stellar",
            &Filter::default(),
            ListingOptions {
                full: true,
                ..ListingOptions::default()
            },
        )?;
        Ok(Self(root))
    }

    fn run(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.0)
            .env("DWAVE_CONFIG", self.0.join("config.toml"))
            .env("DWAVE_DB", self.0.join("cache.db"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.0)
            .args(args)
            .args(["--program", "stellar", "--offline"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "args={args:?}; stdout={}; stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn records(&self, args: &[&str]) -> Vec<Value> {
        self.run(args)
            .lines()
            .map(|line| {
                let record: Value = serde_json::from_str(line).unwrap();
                assert_eq!(record["schema"], "dwave/v1");
                assert_eq!(record["meta"]["requests"], 0);
                assert_eq!(record["meta"]["partial"], false);
                record
            })
            .collect()
    }
}

#[test]
fn classify_is_opt_in_and_preserves_pagination_and_detail() -> Result<()> {
    let fixture = Fixture::new()?;
    let expected = [
        json!([
            {"category": "contract", "reasons": ["title: soroban contract"]},
            {"category": "frontend", "reasons": ["label: frontend"]},
            {"category": "test", "reasons": ["body: unit tests"]}
        ]),
        json!([
            {"category": "integration", "reasons": ["body: freighter"]},
            {"category": "docs", "reasons": ["title: readme"]}
        ]),
        json!([{"category": "unknown", "reasons": ["no recognized issue signals"]}]),
    ];
    let all = fixture.records(&["issues", "--all", "--classify", "--ndjson"]);
    assert_eq!(all.len(), IDS.len());

    for (index, id) in IDS.into_iter().enumerate() {
        let page = (index + 1).to_string();
        let mut args = vec!["issues", "--limit", "1", "--page", &page, "--json"];
        let baseline = fixture.records(&args);
        assert!(baseline[0]["data"][0].get("classification").is_none());
        args.push("--classify");
        let classified = fixture.records(&args);
        assert_eq!(classified[0]["page"], baseline[0]["page"]);
        assert_eq!(classified[0]["page"]["total"], IDS.len());

        let row = &classified[0]["data"][0];
        assert_eq!(row["id"], id);
        assert_eq!(row["classification"], expected[index]);
        assert_eq!(row, &all[index]["data"][0]);
        let mut unchanged = row.clone();
        unchanged.as_object_mut().unwrap().remove("classification");
        assert_eq!(unchanged, baseline[0]["data"][0]);

        let detail = fixture.records(&["issue", "show", id, "--classify", "--json"]);
        assert_eq!(detail[0]["data"]["classification"], expected[index]);
        let detail = fixture.records(&["issue", "show", id, "--json"]);
        assert!(detail[0]["data"].get("classification").is_none());
    }

    let human = fixture.run(&["issue", "show", IDS[0], "--classify"]);
    assert!(human.contains("title: soroban contract"), "{human}");
    assert!(human.contains("label: frontend"), "{human}");
    let human = fixture.run(&["issues", "--classify"]);
    assert!(human.contains("frontend"), "{human}");
    assert!(human.contains("unknown"), "{human}");
    Ok(())
}
