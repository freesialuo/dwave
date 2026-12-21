use serde_json::{json, Value};
use std::{process::Command, sync::Arc, time::Duration};
use wave_core::{
    engine::Freshness,
    gateway::{Gateway, GetRequest, HostPolicy, HttpResponse, HttpTransport, TransportError},
    github::GitHubClient,
    store::Store,
};

struct PublicRepo;

impl HttpTransport for PublicRepo {
    fn get(
        &self,
        _: &GetRequest,
        url: &reqwest::Url,
        _: Duration,
    ) -> Result<HttpResponse, TransportError> {
        let body = match url.path() {
            "/repos/example/demo" => {
                json!({"private":false,"full_name":"example/demo","default_branch":"main"})
            }
            "/repos/example/demo/commits" => {
                json!([{"sha":"a".repeat(40),"commit":{"tree":{"sha":"b".repeat(40)}}}])
            }
            "/repos/example/demo/git/trees/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" => {
                json!({"truncated":false,"tree":[{"type":"blob","mode":"100644","path":"app/yarn.lock"}]})
            }
            _ => panic!("unexpected {url}"),
        };
        Ok(HttpResponse {
            status: 200,
            headers: Default::default(),
            body: serde_json::to_vec(&body).unwrap(),
        })
    }
}

#[test]
fn inspection_offline_rechecks_local_tools_without_persisting_them() -> anyhow::Result<()> {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("inspect-tools-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let gateway = Arc::new(Gateway::with_transport(
        3,
        HostPolicy::default(),
        PublicRepo,
    )?);
    let client = GitHubClient::with_token(gateway.clone(), Duration::from_secs(60), None);
    let db = dir.join("cache.db");
    client.inspect(
        &Store::open(&db)?,
        "example/demo",
        Freshness::Fresh,
        chrono::Utc::now(),
    )?;
    assert_eq!(gateway.metrics().requests, 3);
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_dwave"))
            .current_dir(&dir)
            .env("PATH", &dir)
            .env("DWAVE_CONFIG", dir.join("config.toml"))
            .env("DWAVE_DB", &db)
            .args(["repo", "inspect", "example/demo", "--offline"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let local: Value = serde_json::from_str(&run(&["--local", "--json"]))?;
    assert_eq!(local["schema"], "dwave/v1");
    assert_eq!(local["meta"]["requests"], 0);
    assert_eq!(local["meta"]["partial"], false);
    assert_eq!(local["data"]["checks"][0]["tool"], "yarn");
    assert_eq!(local["data"]["checks"][0]["status"], "missing");
    assert_eq!(
        local,
        serde_json::from_str::<Value>(&run(&["--local", "--ndjson"]))?
    );
    let remote: Value = serde_json::from_str(&run(&["--json"]))?;
    assert_eq!(remote["data"]["checks"][0]["status"], "unchecked");
    assert_eq!(remote["data"]["evidence"], local["data"]["evidence"]);
    assert!(run(&["--local"]).contains("yarn · missing  [app/yarn.lock]"));
    Ok(())
}

#[test]
fn inspect_offline_cache_miss_and_invalid_repository() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("inspect-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |repo: &str| {
        Command::new(env!("CARGO_BIN_EXE_dwave"))
            .env("DWAVE_CONFIG", dir.join("config.toml"))
            .env("DWAVE_DB", dir.join("cache.db"))
            .args(["repo", "inspect", repo, "--offline", "--json"])
            .output()
            .unwrap()
    };
    let out = run("example/demo");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["meta"]["partial"], true);
    assert_eq!(report["meta"]["requests"], 0);
    assert_eq!(report["data"]["status"], "unavailable");
    for invalid in ["../project", "a/b/c", "a/repo?query", "https://example.com"] {
        assert_eq!(run(invalid).status.code(), Some(2));
    }
}
