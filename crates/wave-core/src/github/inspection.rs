//! Read an allowlisted subset of one Git tree. Only derived evidence enters SQLite.
use super::*;
use crate::{
    engine::Refresh,
    inspect::{stack, Inspection},
};
use base64::prelude::*;

const FILE_LIMIT: usize = 16;
const BYTE_LIMIT: u64 = 64 * 1024;

impl Inspection {
    /// Validate the repository before opening a network request.
    pub fn validate_repo(repo: &str) -> Result<()> {
        valid_repo(repo).map(|_| ())
    }

    fn report(mut self, at: Option<DateTime<Utc>>, warning: Option<String>) -> Refresh<Self> {
        let mut warnings = std::mem::take(&mut self.analysis.warnings);
        warnings.extend(warning);
        Refresh {
            partial: self.truncated || !warnings.is_empty(),
            warnings,
            data: self,
            as_of: at,
        }
    }
}

impl GitHubClient {
    /// Read a public repository at its default branch tip. Each cache entry
    /// replaces the entire previous snapshot, never individual paths.
    pub fn inspect(
        &self,
        store: &Store,
        repo: &str,
        mode: Freshness,
        now: DateTime<Utc>,
    ) -> Result<Refresh<Inspection>> {
        let repo = valid_repo(repo)?;
        let key = format!("inspection:v1:{repo}");
        let cached = read_cache(store, &key)?;
        let at = cached.as_ref().map(|c| c.fetched_at);
        let previous = cached
            .map(|page| serde_json::from_value::<Inspection>(page.body))
            .transpose()
            .context("invalid cached inspection")?;
        let previous = previous.unwrap_or_else(|| Inspection {
            repo: repo.clone(),
            status: "unavailable".into(),
            ..Default::default()
        });
        if !mode.allows_fetch(at, self.ttl, now) {
            let warning = if at.is_none() {
                Some("no cached inspection; run online first".into())
            } else if Freshness::Default.allows_fetch(at, self.ttl, now) {
                Some("cached inspection is stale; refresh online".into())
            } else {
                None
            };
            return Ok(previous.report(at, warning));
        }
        let mut data = Inspection {
            repo: repo.clone(),
            status: "inspected".into(),
            ..Default::default()
        };
        if let Err(error) = self.read_tree(&mut data) {
            let warning = format!("GitHub inspection incomplete: {error:#}");
            if at.is_some() || data.commit.is_none() {
                return Ok(previous.report(at, Some(warning)));
            }
            data.truncated = true;
            return Ok(data.report(Some(now), Some(warning)));
        }
        write_cache(
            store,
            &key,
            &CachedPage {
                body: serde_json::to_value(&data)?,
                etag: None,
                next: None,
                fetched_at: now,
            },
        )?;
        Ok(data.report(Some(now), None))
    }

    fn inspection_get(&self, base: &str, endpoint: &str) -> Result<Value> {
        let mut request = GetRequest::new(format!("{base}{endpoint}"));
        request.accept = Some("application/vnd.github+json".into());
        // Public inspection never launches a credential helper from PATH.
        request.bearer_token = self.token.get().cloned().unwrap_or_else(environment_token);
        self.gateway
            .get_json(request)?
            .body
            .context("repository or object not found or inaccessible")
    }

    fn read_tree(&self, data: &mut Inspection) -> Result<()> {
        let base = format!("https://{HOST}/repos/{}", data.repo);
        let metadata = self.inspection_get(&base, "")?;
        ensure!(
            metadata["private"] == false
                && metadata["full_name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&data.repo)),
            "expected a public repository matching the requested name"
        );
        let branch = metadata["default_branch"]
            .as_str()
            .filter(|s| !matches!(*s, "" | "." | "..") && !s.chars().any(char::is_control))
            .context("missing or invalid default branch")?;
        data.branch = Some(branch.into());
        let mut url = Url::parse(&format!("{base}/commits"))?;
        url.query_pairs_mut()
            .append_pair("sha", branch)
            .append_pair("per_page", "1");
        let head = match self.inspection_get(url.as_str(), "") {
            Err(e)
                if e.downcast_ref::<HttpStatus>()
                    .is_some_and(|h| h.status == 409) =>
            {
                data.status = "empty".into();
                return Ok(());
            }
            other => other?,
        };
        let tip = head
            .as_array()
            .and_then(|rows| rows.first())
            .context("missing branch tip")?;
        data.commit = Some(sha(&tip["sha"])?.into());
        let tree_id = sha(&tip["commit"]["tree"]["sha"])?;
        let tree = self.inspection_get(&base, &format!("/git/trees/{tree_id}?recursive=1"))?;
        let entries = tree["tree"].as_array().context("missing repository tree")?;
        let mut candidates: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                let path = entry["path"].as_str()?;
                (entry["type"] == "blob"
                    && matches!(entry["mode"].as_str(), Some("100644" | "100755"))
                    && stack::accepts(path))
                .then_some((path, entry))
            })
            .collect();
        // Prefer shallow manifests to examples and documentation in large trees.
        candidates.sort_unstable_by_key(|(path, _)| {
            let priority = match path.rsplit('/').next().unwrap_or_default() {
                "Cargo.toml" | "package.json" | "rust-toolchain.toml" | "rust-toolchain" => 0,
                _ if path.ends_with(".md") || path.starts_with(".github/") => 2,
                _ => 1,
            };
            (priority, path.matches('/').count(), *path)
        });
        data.matched_files = candidates.len();
        data.truncated = tree["truncated"] != false || candidates.len() > FILE_LIMIT;
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        let mut failure = None;
        for (path, entry) in candidates.into_iter().take(FILE_LIMIT) {
            let text = if stack::name_only(path) {
                String::new()
            } else if entry["size"].as_u64().is_none_or(|n| n > BYTE_LIMIT) {
                data.truncated = true;
                continue;
            } else {
                match self.read_blob(&base, entry) {
                    // The same commit yields the same content: skip it and cache the rest.
                    Ok(blob) => match decode_blob(entry, &blob) {
                        Ok(text) => text,
                        Err(e) => {
                            skipped.push(format!("skipped {path}: {e}"));
                            continue;
                        }
                    },
                    Err(e) => {
                        failure = Some(e.context(format!("reading {path}")));
                        break;
                    }
                }
            };
            data.files.push(path.to_owned());
            files.push((path.to_owned(), text));
        }
        data.analysis = stack::analyze(&files);
        if data.truncated {
            data.analysis.warnings.push(
                "limited coverage: incomplete tree, over 16 matches or files exceeding 64 KiB"
                    .into(),
            );
        }
        data.truncated |= !skipped.is_empty();
        data.analysis.warnings.extend(skipped);
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }

    fn read_blob(&self, base: &str, entry: &Value) -> Result<Value> {
        let id = sha(&entry["sha"])?;
        let blob = self.inspection_get(base, &format!("/git/blobs/{id}"))?;
        ensure!(
            blob["sha"] == id && blob["encoding"] == "base64",
            "unexpected Git blob"
        );
        Ok(blob)
    }
}

fn decode_blob(entry: &Value, blob: &Value) -> Result<String> {
    let encoded = blob["content"]
        .as_str()
        .filter(|s| s.len() <= 2 * BYTE_LIMIT as usize)
        .context("missing or oversized blob")?;
    let bytes = BASE64_STANDARD
        .decode(encoded.replace(['\r', '\n'], ""))
        .context("invalid Git blob")?;
    ensure!(entry["size"] == bytes.len(), "Git blob size mismatch");
    String::from_utf8(bytes).context("file is not UTF-8")
}

fn sha(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("invalid Git object ID")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::tests::{exchange, scripted, Exchange};

    const REPO: &str = "https://api.github.com/repos/o/r";
    const BRANCH: &str = "https://api.github.com/repos/o/r/commits?sha=feat%2Fmain&per_page=1";
    const TREE: &str = "https://api.github.com/repos/o/r/git/trees/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb?recursive=1";
    const BLOB: &str =
        "https://api.github.com/repos/o/r/git/blobs/cccccccccccccccccccccccccccccccccccccccc";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FILE: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn response(url: &'static str, status: u16, body: Value) -> Exchange {
        exchange(url, status, None, None, None, body)
    }
    fn snapshot() -> Vec<Exchange> {
        let text = r#"{"scripts":{"test":"secret command"}}"#;
        vec![
            response(
                REPO,
                200,
                json!({"private":false,"full_name":"O/R","default_branch":"feat/main"}),
            ),
            response(
                BRANCH,
                200,
                json!([{"sha":HEAD,"commit":{"tree":{"sha":"b".repeat(40)}}}]),
            ),
            response(
                TREE,
                200,
                json!({"truncated":false,"tree":[
                    {"type":"blob","mode":"100644","path":"web/package.json","sha":FILE,"size":text.len()},
                    {"type":"blob","mode":"120000","path":"Cargo.toml","sha":FILE,"size":2},
                    {"type":"blob","mode":"100644","path":"web/package-lock.json","sha":FILE,"size":999999},
                    {"type":"blob","mode":"100644","path":".env","sha":FILE,"size":10}
                ]}),
            ),
            response(
                BLOB,
                200,
                json!({"sha":FILE,"encoding":"base64","content":BASE64_STANDARD.encode(text)}),
            ),
        ]
    }

    #[test]
    fn inspection_pins_files_and_reuses_only_remote_evidence() -> Result<()> {
        let store = Store::memory()?;
        let now = Utc::now();
        let script = scripted(4, Some("fixture-token"), snapshot())?;
        let cold = script
            .client
            .inspect(&store, "O/R", Freshness::Default, now)?;
        assert_eq!(script.requests(), 4);
        assert!(!cold.partial, "{:?}", cold.warnings);
        assert_eq!(cold.data.commit.as_deref(), Some(HEAD));
        assert_eq!(cold.data.files.len(), 2);
        assert!(cold.data.files.contains(&"web/package.json".into()));
        let expected = serde_json::to_value(cold.data)?;
        assert!(!expected.to_string().contains("secret command"));
        for mode in [Freshness::Default, Freshness::Offline] {
            let cached = script.client.inspect(&store, "o/r", mode, now)?;
            assert_eq!(serde_json::to_value(cached.data)?, expected);
            assert!(!cached.partial);
        }
        let other = script
            .client
            .inspect(&store, "o/other", Freshness::Offline, now)?;
        assert!(other.partial && other.data.files.is_empty());
        let interrupted = script
            .client
            .inspect(&store, "o/r", Freshness::Fresh, now)?;
        assert!(interrupted.partial);
        assert_eq!(serde_json::to_value(interrupted.data)?, expected);
        assert_eq!(script.requests(), 4);
        Ok(())
    }

    #[test]
    fn inspection_truncates_and_replaces_the_snapshot_without_mixing_commits() -> Result<()> {
        let store = Store::memory()?;
        let now = Utc::now();
        let mut replies = snapshot();
        replies.extend(snapshot().into_iter().take(1));
        replies.push(response(
            BRANCH,
            200,
            json!([{"sha":FILE,"commit":{"tree":{"sha":"b".repeat(40)}}}]),
        ));
        let mut tree =
            vec![json!({"type":"blob","mode":"100644","path":"Cargo.toml","size":65537})];
        tree.extend((0..18).map(
            |i| json!({"type":"blob","mode":"100644","path":format!("app{i}/tsconfig.json")}),
        ));
        replies.push(response(TREE, 200, json!({"tree":tree,"truncated":false})));
        let script = scripted(7, None, replies)?;
        script
            .client
            .inspect(&store, "o/r", Freshness::Default, now)?;
        let report = script
            .client
            .inspect(&store, "o/r", Freshness::Fresh, now)?;
        assert!(report.partial && report.data.truncated);
        assert_eq!(report.data.matched_files, 19);
        assert_eq!(report.data.files.len(), 15);
        assert!(report
            .data
            .files
            .iter()
            .all(|p| p.ends_with("/tsconfig.json")));
        assert_eq!(report.data.commit.as_deref(), Some(FILE));
        let offline = script
            .client
            .inspect(&store, "o/r", Freshness::Offline, now)?;
        assert_eq!(
            serde_json::to_value(offline.data)?,
            serde_json::to_value(report.data)?
        );
        assert_eq!(script.requests(), 7);
        Ok(())
    }

    #[test]
    fn inspection_bounds_public_reads_and_reports_failures() -> Result<()> {
        let now = Utc::now();
        for (status, body) in [
            (404, json!({})),
            (403, json!({})),
            (200, json!({"private":true,"full_name":"o/r"})),
        ] {
            let script = scripted(4, None, [response(REPO, status, body)])?;
            let report = script
                .client
                .inspect(&Store::memory()?, "o/r", Freshness::Fresh, now)?;
            assert_eq!(script.requests(), 1);
            assert!(report.partial && !report.warnings.is_empty());
            assert_eq!(report.data.status, "unavailable");
        }
        let script = scripted(3, None, snapshot())?;
        let report = script
            .client
            .inspect(&Store::memory()?, "o/r", Freshness::Fresh, now)?;
        assert!(report.partial && report.data.truncated);
        assert_eq!(script.requests(), 3);
        let mut replies = snapshot();
        replies[1] = response(BRANCH, 409, json!({}));
        let script = scripted(3, None, replies)?;
        let report = script
            .client
            .inspect(&Store::memory()?, "o/r", Freshness::Fresh, now)?;
        assert_eq!(report.data.status, "empty");
        assert_eq!(script.requests(), 2);
        Ok(())
    }

    #[test]
    fn inspection_skips_undecodable_files_and_caches_the_rest() -> Result<()> {
        let store = Store::memory()?;
        let now = Utc::now();
        let text = "Soroban contracts";
        let encoded = |bytes: &[u8]| BASE64_STANDARD.encode(bytes);
        let blobs = [
            ("a/README.md", 4, encoded(b"caf\xe9")),
            ("b/README.md", 3, "!!!!".into()),
            ("c/README.md", 5, encoded(b"text")),
            ("d/README.md", 4, "A".repeat(2 * BYTE_LIMIT as usize + 1)),
            ("e/README.md", text.len(), encoded(text.as_bytes())),
        ];
        let tree: Vec<_> = blobs
            .iter()
            .map(|(path, size, _)| {
                json!({"type":"blob","mode":"100644","path":path,"sha":FILE,"size":size})
            })
            .collect();
        let mut replies = snapshot();
        replies.truncate(2);
        replies.push(response(TREE, 200, json!({"truncated":false,"tree":tree})));
        replies.extend(blobs.into_iter().map(|(_, _, content)| {
            let body = json!({"sha":FILE,"encoding":"base64","content":content});
            response(BLOB, 200, body)
        }));
        let script = scripted(8, None, replies)?;
        let report = script
            .client
            .inspect(&store, "o/r", Freshness::Default, now)?;
        assert_eq!(script.requests(), 8);
        assert_eq!(
            report.warnings,
            [
                "skipped a/README.md: file is not UTF-8",
                "skipped b/README.md: invalid Git blob",
                "skipped c/README.md: Git blob size mismatch",
                "skipped d/README.md: missing or oversized blob",
            ]
        );
        assert!(report.partial && report.data.truncated);
        assert_eq!(report.data.status, "inspected");
        assert_eq!(report.data.matched_files, 5);
        assert_eq!(report.data.files, ["e/README.md"]);
        assert_eq!(report.data.analysis.evidence[0].name, "soroban");
        // The partial snapshot answers later reads without another request.
        for mode in [Freshness::Default, Freshness::Offline] {
            let cached = script.client.inspect(&store, "o/r", mode, now)?;
            assert_eq!(cached.warnings, report.warnings);
            assert!(cached.partial);
            assert_eq!(
                serde_json::to_value(cached.data)?,
                serde_json::to_value(&report.data)?
            );
        }
        assert_eq!(script.requests(), 8);
        Ok(())
    }

    #[test]
    fn inspection_aborts_on_request_failures_without_caching() -> Result<()> {
        for status in [403, 429] {
            let store = Store::memory()?;
            let now = Utc::now();
            let mut replies = snapshot();
            replies[3] = response(BLOB, status, json!({}));
            let script = scripted(4, None, replies)?;
            let report = script
                .client
                .inspect(&store, "o/r", Freshness::Default, now)?;
            assert!(report.partial && report.data.truncated);
            assert!(report.data.files.is_empty());
            assert!(report.warnings[0].starts_with("GitHub inspection incomplete"));
            let offline = script
                .client
                .inspect(&store, "o/r", Freshness::Offline, now)?;
            assert_eq!(offline.data.status, "unavailable");
            assert_eq!(script.requests(), 4);
        }
        Ok(())
    }
}
