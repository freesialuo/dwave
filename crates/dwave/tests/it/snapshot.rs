use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::Url;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Command, sync::Arc, time::Duration};
use wave_core::{
    engine::{Engine, EngineConfig, Freshness},
    gateway::{
        Gateway, GetRequest, GraphQlRequest, HostPolicy, HttpResponse, HttpTransport,
        TransportError,
    },
    github::GitHubClient,
    source::{Page, RemoteQuery, WaveSource},
    store::Store,
};

const ID: &str = "a20c6508-701d-44b4-af3b-8f2055cd58de";
const PROGRAM: &str = "snapshot-program";
const REPO: &str = "org/project";
const REF: &str = "org/project#42";
const PR: &str = "https://github.com/org/project/pull/45";

struct Schedule(DateTime<Utc>);

impl WaveSource for Schedule {
    fn program(&self, slug: &str) -> Result<Value> {
        Ok(json!({"id": PROGRAM, "slug": slug}))
    }

    fn waves(&self, _: &str, _: u32) -> Result<Vec<Value>> {
        Ok(vec![
            json!({"id": "previous", "waveNumber": 6, "status": "closed",
                "startDate": self.0 - TimeDelta::hours(8), "endDate": self.0 - TimeDelta::hours(4)}),
            json!({"id": "current", "waveNumber": 7, "status": "active",
                "startDate": self.0 - TimeDelta::hours(4), "endDate": self.0 + TimeDelta::hours(4)}),
        ])
    }

    fn issues_page(&self, _: &RemoteQuery, _: Option<&str>) -> Result<Page<Value>> {
        unreachable!()
    }

    fn issue(&self, _: &str) -> Result<Option<Value>> {
        unreachable!()
    }
}

struct GitHubFixture(Value);

impl HttpTransport for GitHubFixture {
    fn get(&self, _: &GetRequest, _: &Url, _: Duration) -> Result<HttpResponse, TransportError> {
        panic!("the fixture only supports a single GraphQL read")
    }

    fn post_graphql(
        &self,
        request: &GraphQlRequest,
        url: &Url,
        _: Duration,
    ) -> Result<HttpResponse, TransportError> {
        assert_eq!(url.as_str(), "https://api.github.com/graphql");
        assert_eq!(request.bearer_token, "fixture-token");
        Ok(HttpResponse {
            status: 200,
            headers: Default::default(),
            body: serde_json::to_vec(&self.0).unwrap(),
        })
    }
}

struct Fixture {
    root: PathBuf,
    now: DateTime<Utc>,
    wave_as_of: DateTime<Utc>,
    store: Store,
}

impl Fixture {
    fn new(name: &str, record: bool) -> Result<Self> {
        let now = DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap();
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "snapshot-{name}-{}-{}",
            std::process::id(),
            now.timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&root)?;
        let mut store = Store::open(root.join("cache.db"))?;
        let schedule = Schedule(now);
        let mut engine = Engine::new(&mut store, &schedule, EngineConfig::default());
        engine.program("stellar", Freshness::Default)?;
        engine.waves(PROGRAM, Freshness::Default)?;
        let wave_as_of = now - TimeDelta::minutes(2);
        if record {
            store.upsert_issue(
                &json!({
                    "id": ID, "waveProgramId": PROGRAM, "title": "Fixture issue", "state": "open",
                    "gitHubIssueNumber": 42, "repo": {"gitHubRepoFullName": REPO},
                "points": 25, "pointsMultiplier": 1.5, "body": "private fixture issue text",
                "prLink": "https://github.com/org/project/pull/47?token=private-fixture-query"
                }),
                wave_as_of,
            )?;
        }
        Ok(Self {
            root,
            now,
            wave_as_of,
            store,
        })
    }

    fn sample(
        &self,
        age: i64,
        comments: Vec<Value>,
        truncated: bool,
        prs: Vec<Value>,
    ) -> Result<DateTime<Utc>> {
        let timeline = json!({"data":{"r0":{"i42":{
            "state": "OPEN", "assignees": {"nodes": []},
            "closedByPullRequestsReferences": {"pageInfo": {"hasNextPage": false}, "nodes": prs},
            "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []},
            "comments": {"pageInfo": {"hasPreviousPage": truncated}, "nodes": comments}
        }}}});
        let gateway = Arc::new(Gateway::with_transport(
            1,
            HostPolicy::default(),
            GitHubFixture(timeline),
        )?);
        let client = GitHubClient::with_token(
            Arc::clone(&gateway),
            Duration::from_secs(1800),
            Some("fixture-token".into()),
        );
        let as_of = self.now - TimeDelta::seconds(age);
        client.enrich(&self.store, REPO, 42, Freshness::Fresh, as_of)?;
        assert_eq!(gateway.metrics().requests, 1);
        Ok(as_of)
    }

    fn comment(&self, login: &str, minutes: i64) -> Value {
        json!({"author": {"login": login, "__typename": "User"},
            "body": "has applied to work on this issue. Private fixture comment text.",
            "createdAt": self.now - TimeDelta::minutes(minutes)})
    }

    fn run(&self, reference: &str, wave: &str, login: &str) -> Result<std::process::Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&self.root)
            .env("DWAVE_DB", self.root.join("cache.db"))
            .env("DWAVE_CONFIG", self.root.join("config.toml"))
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env("PATH", &self.root)
            .args([
                "issue",
                "snapshot",
                reference,
                "--wave",
                wave,
                "--user",
                login,
                "--json",
                "--offline",
                "--max-requests",
                "1",
            ])
            .output()?)
    }

    fn capture(
        &self,
        reference: &str,
        wave: &str,
        login: &str,
        name: &str,
        partial: bool,
    ) -> Result<Value> {
        let output = self.run(reference, wave, login)?;
        assert!(output.status.success(), "{output:?}");
        let text = std::str::from_utf8(&output.stdout)?;
        for secret in [
            "fixture-token",
            "cache.db",
            "Private fixture comment text",
            "private fixture issue text",
            "private-fixture-query",
        ] {
            assert!(!text.contains(secret), "export contained {secret:?}");
        }
        if let Some(path) = self.root.to_str() {
            assert!(!text.contains(path));
        }
        fs::write(self.root.join(name), &output.stdout)?;
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["schema"], "dwave/v1");
        assert_eq!(report["meta"]["program"], "stellar");
        assert_eq!(report["meta"]["requests"], 0);
        assert_eq!(report["meta"]["partial"], partial, "{report}");
        assert_eq!(report["data"]["kind"], "issue_snapshot");
        Ok(report)
    }
}

#[test]
fn snapshot_preserves_earlier_captures_as_applications_and_links_change() -> Result<()> {
    let fixture = Fixture::new("cycle", true)?;
    let others = || {
        vec![
            fixture.comment("older-round", 300),
            fixture.comment("before", 30),
        ]
    };
    let before_at = fixture.sample(60, others(), false, vec![])?;
    let before = fixture.capture(REF, "current", "Example-User", "before.json", false)?;
    let data = &before["data"];
    assert_eq!(data["program"], json!({"id": PROGRAM, "slug": "stellar"}));
    assert_eq!(
        data["wave"],
        json!({"id": "current", "number": 7,
        "since": fixture.now - TimeDelta::hours(4), "until": fixture.now + TimeDelta::hours(4)})
    );
    assert_eq!(data["issue"]["wave_id"], ID);
    assert_eq!(data["issue"]["repo"], REPO);
    assert_eq!(data["issue"]["number"], 42);
    assert_eq!(
        data["issue"]["github_url"],
        "https://github.com/org/project/issues/42"
    );
    assert_eq!(
        data["issue"]["wave_url"],
        format!("https://www.drips.network/wave/stellar/issues/{ID}")
    );
    assert_eq!(
        data["issue"]["apply_url"],
        format!("https://www.drips.network/wave/stellar/issues/{ID}/apply")
    );
    assert_eq!(data["issue"]["weighted_points"], 38);
    assert_eq!(
        data["issue"]["wave_pr_url"],
        "https://github.com/org/project/pull/47"
    );
    assert_eq!(data["login"], "Example-User");
    assert_eq!(data["wave_as_of"], json!(fixture.wave_as_of));
    assert_eq!(data["github_as_of"], json!(before_at));
    assert_eq!(data["observed_at"], before["meta"]["as_of"]);
    let observed_at: DateTime<Utc> = serde_json::from_value(data["observed_at"].clone())?;
    assert!(observed_at > before_at);
    assert_eq!(
        data["applicants"],
        json!({"coverage": "complete", "visible_count": 1})
    );
    assert_eq!(
        data["application"],
        json!({"status": "absent", "visible_position": null, "applied_at": null})
    );
    assert_eq!(
        data["pull_requests"],
        json!({"coverage": "complete", "links": []})
    );

    let mut applied = others();
    applied.extend([
        fixture.comment("example-user", 20),
        fixture.comment("Example-User", 10),
    ]);
    let after_at = fixture.sample(
        45,
        applied,
        false,
        vec![json!({"url": PR, "state": "OPEN", "isDraft": false})],
    )?;
    let after = fixture.capture(ID, "7", "Example-User", "after.json", false)?;
    let data = &after["data"];
    assert_eq!(data["github_as_of"], json!(after_at));
    assert_eq!(data["applicants"]["visible_count"], 2);
    assert_eq!(
        data["application"],
        json!({"status": "visible", "visible_position": 2,
        "applied_at": fixture.now - TimeDelta::minutes(20)})
    );
    assert_eq!(
        data["pull_requests"]["links"],
        json!([{"url": PR, "state": "open", "closes": true}])
    );

    let previous = fixture.capture(REF, "6", "older-round", "previous.json", false)?;
    assert_eq!(previous["data"]["wave"]["number"], 6);
    assert_eq!(previous["data"]["applicants"]["visible_count"], 1);
    assert_eq!(previous["data"]["application"]["visible_position"], 1);
    assert_eq!(
        previous["data"]["application"]["applied_at"],
        json!(fixture.now - TimeDelta::minutes(300))
    );
    let other = fixture.capture(REF, "7", "before", "other.json", false)?;
    assert_eq!(other["data"]["application"]["visible_position"], 1);

    fixture.sample(30, vec![fixture.comment("example-user", 20)], false, vec![])?;
    let later = fixture.capture(REF, "7", "Example-User", "later.json", false)?;
    assert_eq!(later["data"]["applicants"]["visible_count"], 1);
    assert_eq!(later["data"]["application"]["visible_position"], 1);
    let removed = fixture.capture(REF, "7", "before", "removed.json", false)?;
    assert_eq!(removed["data"]["application"]["status"], "absent");
    for (name, expected) in [("before.json", before), ("after.json", after)] {
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(fixture.root.join(name))?)?,
            expected
        );
    }
    Ok(())
}

#[test]
fn snapshot_distinguishes_truncated_missing_and_stale_evidence() -> Result<()> {
    let fixture = Fixture::new("coverage", true)?;
    let missing = fixture.capture(REF, "7", "someone", "missing.json", true)?;
    assert!(missing["data"]["github_as_of"].is_null());
    assert_eq!(
        missing["data"]["applicants"],
        json!({"coverage": "unknown", "visible_count": null})
    );
    assert_eq!(missing["data"]["application"]["status"], "unknown");
    assert_eq!(
        missing["data"]["pull_requests"],
        json!({"coverage": "unknown", "links": null})
    );

    let prewave_at = fixture.sample(5 * 3600, vec![], false, vec![])?;
    let prewave = fixture.capture(REF, "7", "someone", "prewave.json", true)?;
    assert_eq!(prewave["data"]["github_as_of"], json!(prewave_at));
    assert!(prewave["data"]["applicants"]["visible_count"].is_null());
    assert_eq!(prewave["data"]["application"]["status"], "unknown");

    let stale_at = fixture.sample(3600, vec![], false, vec![])?;
    let stale = fixture.capture(REF, "7", "someone", "stale.json", true)?;
    assert_eq!(stale["data"]["github_as_of"], json!(stale_at));
    assert_eq!(stale["data"]["applicants"]["visible_count"], 0);
    assert_eq!(stale["data"]["application"]["status"], "absent");

    fixture.sample(10, vec![fixture.comment("visible", 30)], true, vec![])?;
    let truncated = fixture.capture(REF, "7", "someone", "truncated.json", true)?;
    assert_eq!(
        truncated["data"]["applicants"],
        json!({"coverage": "truncated", "visible_count": 1})
    );
    assert_eq!(truncated["data"]["application"]["status"], "unknown");
    let visible = fixture.capture(REF, "7", "visible", "visible.json", true)?;
    assert_eq!(visible["data"]["application"]["status"], "visible");
    assert_eq!(
        visible["data"]["application"]["applied_at"],
        json!(fixture.now - TimeDelta::minutes(30))
    );

    let empty = Fixture::new("wave-miss", false)?;
    let output = empty.run(REF, "7", "someone")?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no cached issue data"));
    Ok(())
}
