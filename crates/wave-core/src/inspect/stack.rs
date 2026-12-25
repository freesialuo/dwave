//! Extract only recognized declarations. Remote text is never a command to execute.

use super::nesting;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Analysis {
    pub evidence: Vec<Evidence>,
    pub requirements: Vec<Requirement>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Evidence {
    pub kind: String,
    pub name: String,
    pub value: String,
    pub path: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Requirement {
    pub tool: String,
    pub version: Option<String>,
    pub path: String,
}

/// Far above real manifests, and far below what a small thread stack can parse.
const MAX_NESTING: usize = 64;

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn lock_manager(file: &str) -> Option<&'static str> {
    Some(match file {
        "package-lock.json" | "npm-shrinkwrap.json" => "npm",
        "pnpm-lock.yaml" => "pnpm",
        "yarn.lock" => "yarn",
        "bun.lock" | "bun.lockb" => "bun",
        _ => return None,
    })
}

pub fn name_only(path: &str) -> bool {
    matches!(split(path).1, "tsconfig.json" | "Cargo.lock") || lock_manager(split(path).1).is_some()
}

/// Only inspect repository-relative paths. Never fetch a real environment or identity file.
pub fn accepts(path: &str) -> bool {
    if path.len() > 512
        || path.contains(['\\', ':'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| {
            matches!(
                part,
                "" | "." | ".." | ".git" | "node_modules" | "target" | "vendor" | "dist"
            )
        })
    {
        return false;
    }
    let (dir, file) = split(path);
    let (parent, folder) = split(dir);
    if path
        .split('/')
        .any(|p| matches!(p, ".stellar" | ".soroban"))
    {
        return matches!(split(parent).1, ".stellar" | ".soroban")
            && folder == "network"
            && file.ends_with(".toml");
    }
    name_only(path)
        || matches!(
            file,
            "Cargo.toml"
                | "package.json"
                | "rust-toolchain"
                | "rust-toolchain.toml"
                | ".nvmrc"
                | ".node-version"
                | "Makefile"
                | "stellar.toml"
                | "soroban.toml"
                | "stellar.json"
                | ".env.example"
        )
        || file.eq_ignore_ascii_case("README.md")
        || file.eq_ignore_ascii_case("CONTRIBUTING.md")
        || (split(dir).1 == ".cargo" && matches!(file, "config" | "config.toml"))
        || (dir == ".github/workflows" && (file.ends_with(".yaml") || file.ends_with(".yml")))
}

const JS_SDK: &[&str] = &[
    "stellar-sdk",
    "@stellar/stellar-sdk",
    "@stellar/freighter-api",
    "@stellar/stellar-base",
    "@stellar/soroban-client",
    "soroban-client",
];
const MANAGERS: &[&str] = &["npm", "pnpm", "yarn", "bun"];
const TASKS: &[&str] = &[
    "test",
    "test:unit",
    "test:e2e",
    "test:integration",
    "test:ci",
    "lint",
    "check",
    "build",
    "typecheck",
    "type-check",
    "verify",
    "ci",
    "format:check",
];

/// Keep version literals and common range syntax, never arbitrary URLs, variables or shell text.
fn version(raw: &str) -> Option<&str> {
    let s = raw.trim();
    let numeric = |val: &str| {
        !val.is_empty()
            && val
                .bytes()
                .all(|b| b.is_ascii_digit() || b".<>=^~*| xX,-".contains(&b))
    };
    let base = s.strip_prefix('v').unwrap_or(s);
    (s.len() <= 64
        && (numeric(base)
            || matches!(s, "stable" | "beta" | "nightly" | "lts/*" | "latest")
            || s.strip_prefix("nightly-").is_some_and(numeric)))
    .then_some(s)
}

/// Whether lowercase `text` has `term` as whole words: "horizontal" is not "horizon".
fn mentions(text: &str, term: &str) -> bool {
    text.match_indices(term).any(|(at, _)| {
        !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric())
            && !text[at + term.len()..].starts_with(|c: char| c.is_ascii_alphanumeric())
    })
}

/// A one-line YAML scalar without its quotes or trailing comment.
fn yaml_scalar(raw: &str) -> &str {
    let raw = raw.trim();
    for quote in ['\'', '"'] {
        if let Some((value, _)) = raw
            .strip_prefix(quote)
            .and_then(|rest| rest.split_once(quote))
        {
            return value;
        }
    }
    let comment = raw
        .match_indices('#')
        .find(|&(at, _)| at == 0 || raw[..at].ends_with([' ', '\t']));
    raw[..comment.map_or(raw.len(), |(at, _)| at)].trim_end()
}

struct Source<'a> {
    path: &'a str,
    report: &'a mut Analysis,
    seen: BTreeSet<(String, String, String)>,
}

impl Source<'_> {
    fn fresh(&mut self, kind: &str, name: &str, value: &str) -> bool {
        const LIMIT: usize = 128;
        if self.seen.len() > LIMIT || !self.seen.insert((kind.into(), name.into(), value.into())) {
            return false;
        }
        if self.seen.len() > LIMIT {
            self.report
                .warnings
                .push(format!("Stopped after {LIMIT} findings in {}", self.path));
            return false;
        }
        true
    }

    fn add(&mut self, kind: &str, name: &str, value: &str) {
        if self.fresh(kind, name, value) {
            self.report.evidence.push(Evidence {
                kind: kind.into(),
                name: name.into(),
                value: value.into(),
                path: self.path.into(),
            });
        }
    }

    fn need(&mut self, tool: &str, ver: Option<&str>) {
        if self.fresh("requirement", tool, ver.unwrap_or_default()) {
            self.report.requirements.push(Requirement {
                tool: tool.into(),
                version: ver.map(str::to_owned),
                path: self.path.into(),
            });
        }
    }

    fn declare(&mut self, tool: &str, raw: &str) {
        let ver = version(raw).unwrap_or("unknown");
        self.add("toolchain", tool, ver);
        self.need(tool, Some(ver));
    }

    fn target(&mut self, target: &str) {
        if matches!(
            target,
            "wasm32-unknown-unknown"
                | "wasm32v1-none"
                | "wasm32-wasip1"
                | "wasm32-wasip2"
                | "wasm32-wasi"
                | "wasm32-unknown-emscripten"
        ) {
            self.add("target", "Rust", target);
            self.need(target, None);
        }
    }

    fn targets(&mut self, targets: &Value) {
        if let Some(target) = targets.as_str() {
            self.target(target);
        } else if let Some(list) = targets.as_array() {
            for item in list.iter().filter_map(Value::as_str) {
                self.target(item);
            }
        }
    }

    fn cargo(&mut self, doc: &Value) {
        self.add(
            "manifest",
            "Cargo",
            if doc["workspace"].is_object() {
                "workspace"
            } else {
                "package"
            },
        );
        self.need("cargo", None);
        let mut msrv = false;
        for section in [&doc["package"], &doc["workspace"]["package"]] {
            if let Some(v) = section["rust-version"].as_str() {
                self.declare("rustc", &format!(">={v}"));
                msrv = true;
            }
        }
        if !msrv {
            self.need("rustc", None);
        }
        let targets = doc["target"]
            .as_object()
            .into_iter()
            .flat_map(|map| map.values());
        for section in [doc, &doc["workspace"]].into_iter().chain(targets) {
            for group in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(deps) = section[group].as_object() {
                    for (key, spec) in deps {
                        let name = spec["package"].as_str().unwrap_or(key);
                        if !matches!(
                            name,
                            "soroban-sdk" | "stellar-sdk" | "stellar-xdr" | "soroban-token-sdk"
                        ) {
                            continue;
                        }
                        let value = if spec["workspace"] == true {
                            "workspace"
                        } else if let Some(raw) = spec.as_str().or_else(|| spec["version"].as_str())
                        {
                            version(raw).unwrap_or("unknown")
                        } else if spec["git"].is_string() {
                            "git"
                        } else if spec["path"].is_string() {
                            "path"
                        } else {
                            continue;
                        };
                        self.add("dependency", name, value);
                    }
                }
            }
        }
    }

    fn package(&mut self, doc: &Value) {
        self.add(
            "manifest",
            "JavaScript",
            if doc.get("workspaces").is_some() {
                "workspace"
            } else {
                "package"
            },
        );
        for group in [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ] {
            for &name in JS_SDK.iter().chain(&["typescript"]) {
                if let Some(spec) = doc[group][name].as_str() {
                    self.add("dependency", name, version(spec).unwrap_or("unknown"));
                }
            }
        }
        if let Some((name, ver)) = doc["packageManager"]
            .as_str()
            .and_then(|v| v.split_once('@'))
        {
            if MANAGERS.contains(&name) {
                self.declare(name, ver.split('+').next().unwrap_or_default());
            }
        }
        for &tool in MANAGERS.iter().chain(&["node"]) {
            if let Some(v) = doc["engines"][tool].as_str() {
                self.declare(tool, v);
            }
        }
        if let Some(scripts) = doc["scripts"].as_object() {
            for (key, body) in scripts {
                if let Some(text) = body.as_str() {
                    if TASKS.contains(&key.as_str()) {
                        self.add("command", key, &format!("scripts.{key}"));
                    }
                    self.command(text);
                }
            }
        }
    }

    // Unknown arguments can change semantics. Keep tool requirements, omit the invocation.
    fn command(&mut self, line: &str) {
        let mut args = line
            .trim_start_matches(['@', ' ', '\t', '\'', '"'])
            .split_ascii_whitespace();
        let (Some(tool), Some(action)) = (args.next(), args.next()) else {
            return;
        };
        let (task, mut invocation) = match (tool, action) {
            ("cargo", "test" | "check" | "clippy" | "fmt" | "build" | "nextest") => {
                self.need("rustc", None);
                (action, format!("cargo {action}"))
            }
            ("stellar", "contract") => match args.next() {
                Some("build") => ("build", String::from("stellar contract build")),
                Some("test") => ("test", String::from("stellar contract test")),
                _ => return,
            },
            (manager, action) if MANAGERS.contains(&manager) => {
                let task = if action == "run" {
                    args.next().unwrap_or_default()
                } else {
                    action
                };
                if !TASKS.contains(&task) {
                    return;
                }
                let run = if action == "run" { " run" } else { "" };
                (task, format!("{manager}{run} {task}"))
            }
            _ => return,
        };
        self.need(tool, None);
        while let Some(arg) = args.next() {
            match arg {
                "--workspace" | "--all" | "--locked" | "--all-targets" | "--all-features"
                | "--release" | "--check" | "--" | "-D" | "warnings" => {}
                "--target" => {
                    if let Some(target) = args.next() {
                        self.target(target);
                    }
                    return;
                }
                "--network" => {
                    if let Some(network) = args.next() {
                        self.config("network", network);
                    }
                    return;
                }
                flag if flag.starts_with("--target=") => {
                    self.target(&flag[9..]);
                    return;
                }
                flag if flag.starts_with("--network=") => {
                    self.config("network", &flag[10..]);
                    return;
                }
                "&&" | "#" => break,
                _ => return,
            }
            invocation.push(' ');
            invocation.push_str(arg);
            if invocation.len() > 160 {
                return;
            }
        }
        if task == "fmt" && !invocation.ends_with(" --check") {
            return;
        }
        self.add("command", task, &invocation);
    }

    fn config(&mut self, key: &str, value: &str) {
        let value = value.trim().trim_matches(['\'', '"']);
        if value.is_empty() || value.starts_with('$') {
            return;
        }
        let normalized = key.to_ascii_lowercase();
        let key = ["vite_", "next_public_", "react_app_", "public_"]
            .iter()
            .find_map(|p| normalized.strip_prefix(p))
            .unwrap_or(&normalized);
        let key = key
            .strip_prefix("stellar_")
            .or_else(|| key.strip_prefix("soroban_"))
            .unwrap_or(key);
        match key {
            "horizon" | "horizonurl" | "horizon_url" | "horizon_server" => {
                self.add("config", "Horizon", "configured")
            }
            "rpc" | "rpcurl" | "rpc_url" | "sorobanrpcurl" | "rpc_server" => {
                self.add("config", "RPC", "configured")
            }
            "network" | "network_passphrase" | "networkpassphrase" | "network_name" => {
                let network = match value.to_ascii_lowercase().as_str() {
                    "testnet" | "test sdf network ; september 2015" => "testnet",
                    "public"
                    | "mainnet"
                    | "pubnet"
                    | "public global stellar network ; september 2015" => "mainnet",
                    "futurenet" | "test sdf future network ; october 2022" => "futurenet",
                    "local" | "standalone" => "local",
                    _ => return,
                };
                self.add("network", "network", network);
            }
            _ => {}
        }
    }

    fn settings(&mut self, doc: &Value) {
        for section in [
            doc,
            &doc["stellar"],
            &doc["soroban"],
            &doc["network"],
            &doc["config"],
        ] {
            if let Some(map) = section.as_object() {
                for (key, value) in map {
                    if let Some(raw) = value.as_str() {
                        self.config(key, raw);
                    }
                }
            }
        }
    }

    fn workflow(&mut self, text: &str) {
        let mut block = None;
        for line in text.lines() {
            let stripped = line.trim_start();
            if stripped.is_empty() || stripped.starts_with('#') {
                continue;
            }
            let indent = line.len() - stripped.len();
            if block.is_some_and(|start| indent > start) {
                self.command(stripped);
                continue;
            }
            block = None;
            let step = stripped.strip_prefix("- ").unwrap_or(stripped);
            if let Some(run) = step.strip_prefix("run:") {
                let raw = run.trim();
                if raw.starts_with(['|', '>']) {
                    // The block is indented past `run` itself, not past its `- `.
                    block = Some(line.len() - step.len());
                } else {
                    self.command(raw.trim_matches(['\'', '"']));
                }
            } else if let Some((key, value)) = step.split_once(':') {
                let value = yaml_scalar(value);
                match key {
                    "uses" => {
                        if let Some(channel) = value
                            .strip_prefix("dtolnay/rust-toolchain@")
                            .and_then(version)
                        {
                            self.declare("rustc", channel);
                        }
                    }
                    "node-version" if version(value).is_some() => self.declare("node", value),
                    "toolchain" if version(value).is_some() => self.declare("rustc", value),
                    "targets" => {
                        for t in value.split(',') {
                            self.target(t.trim());
                        }
                    }
                    _ => self.config(key, value),
                }
            }
        }
    }

    fn read(&mut self, text: &str) {
        let (dir, file) = split(self.path);
        match file {
            "Cargo.lock" => self.add("manifest", "Cargo", "lockfile"),
            "tsconfig.json" => self.add("config", "TypeScript", "configured"),
            file if lock_manager(file).is_some() => {
                let manager = lock_manager(file).unwrap();
                self.add("manifest", manager, "lockfile");
                self.need(manager, None);
            }
            "package.json" | "stellar.json" => match serde_json::from_str::<Value>(text) {
                Ok(doc) if doc.is_object() => {
                    if file == "package.json" {
                        self.package(&doc);
                    }
                    self.settings(&doc);
                }
                _ => self.invalid(),
            },
            "Makefile" => {
                for line in text.lines() {
                    if line.starts_with('\t') {
                        self.command(line.trim_start());
                    } else if let Some((name, _)) = line.split_once(':') {
                        if TASKS.contains(&name) {
                            self.add("command", name, &format!("make {name}"));
                        }
                    }
                }
            }
            ".nvmrc" | ".node-version" => self.declare("node", text.trim()),
            ".env.example" => {
                for line in text.lines() {
                    if let Some((key, v)) = line.split_once('=') {
                        self.config(key.trim(), v);
                    }
                }
            }
            "rust-toolchain" if !text.contains('[') => self.declare("rustc", text.trim()),
            _ if dir == ".github/workflows" => self.workflow(text),
            _ if file.to_ascii_lowercase().ends_with(".md") => {
                let lower = text.to_ascii_lowercase();
                for &term in JS_SDK.iter().chain(&[
                    "soroban-sdk",
                    "freighter",
                    "soroban",
                    "stellar cli",
                    "horizon",
                    "stellar rpc",
                ]) {
                    if mentions(&lower, term) {
                        self.add("hint", term, "mentioned");
                    }
                }
            }
            _ if nesting::toml(text) > MAX_NESTING => self.report.warnings.push(format!(
                "Could not parse {}: nesting is too deep",
                self.path
            )),
            _ => match toml::from_str::<Value>(text) {
                Ok(doc) => match file {
                    "Cargo.toml" => self.cargo(&doc),
                    "rust-toolchain" | "rust-toolchain.toml" => {
                        if let Some(channel) = doc["toolchain"]["channel"].as_str() {
                            self.declare("rustc", channel);
                        }
                        self.targets(&doc["toolchain"]["targets"]);
                    }
                    "config" | "config.toml" => self.targets(&doc["build"]["target"]),
                    _ => self.settings(&doc),
                },
                Err(_) => self.invalid(),
            },
        }
    }

    fn invalid(&mut self) {
        self.report
            .warnings
            .push(format!("Could not parse {}", self.path));
    }
}

pub fn analyze(files: &[(String, String)]) -> Analysis {
    let mut report = Analysis::default();
    for (path, text) in files {
        if accepts(path) {
            Source {
                path,
                report: &mut report,
                seen: BTreeSet::new(),
            }
            .read(text);
        }
    }

    for e in &mut report.evidence {
        if e.kind == "manifest" && e.name == "JavaScript" {
            if manager(&report.requirements, &e.path) != Some("bun")
                && !report
                    .requirements
                    .iter()
                    .any(|r| r.path == e.path && r.tool == "node")
            {
                report.requirements.push(Requirement {
                    tool: "node".into(),
                    version: None,
                    path: e.path.clone(),
                });
            }
        } else if e.kind == "command" && e.value.starts_with("scripts.") {
            if let Some(tool) = manager(&report.requirements, &e.path) {
                e.value = format!("{tool} run {}", e.name);
            }
        }
    }
    let mut seen = BTreeSet::new();
    report.evidence.retain(|e| seen.insert(e.clone()));
    report
}

/// A nested project may inherit its manager from the workspace root. Leave ambiguous
/// script invocations as script names if multiple managers were found at the same level.
fn manager<'a>(requirements: &'a [Requirement], path: &str) -> Option<&'a str> {
    let mut dir = split(path).0;
    loop {
        let mut tools = requirements.iter().filter(|r| {
            let (folder, file) = split(&r.path);
            folder == dir
                && (file == "package.json" || lock_manager(file).is_some())
                && MANAGERS.contains(&r.tool.as_str())
        });
        if let Some(first) = tools.next() {
            return tools
                .all(|r| r.tool == first.tool)
                .then_some(first.tool.as_str());
        }
        if dir.is_empty() {
            return None;
        }
        dir = split(dir).0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect(files: &[(&str, &str)]) -> Analysis {
        let files = files
            .iter()
            .map(|&(path, text)| (path.into(), text.into()))
            .collect::<Vec<_>>();
        analyze(&files)
    }

    impl Analysis {
        fn has(&self, kind: &str, name: &str, value: &str, path: &str) -> bool {
            self.evidence
                .iter()
                .any(|e| e.kind == kind && e.name == name && e.value == value && e.path == path)
        }
        fn needs(&self, tool: &str, version: Option<&str>, path: &str) -> bool {
            self.requirements
                .iter()
                .any(|r| r.tool == tool && r.version.as_deref() == version && r.path == path)
        }
    }

    #[test]
    fn limits_paths_and_only_uses_lockfile_names() {
        assert!(accepts("apps/web/package.json"));
        assert!(accepts(".github/workflows/build.yaml"));
        assert!(name_only("frontend/pnpm-lock.yaml"));
        assert!(name_only("bun.lockb"));
        for path in [
            "a/.env",
            ".env.local",
            "src/main.rs",
            "node_modules/x/package.json",
            "../Cargo.toml",
            "a\\package.json",
            "/package.json",
            "a\n/Cargo.toml",
            ".stellar/identity/testnet.toml",
            ".github/not-a-workflow.yml",
        ] {
            assert!(!accepts(path), "{path:?}");
        }
    }

    #[test]
    fn rust_workspace_distinguishes_sdk_source_toolchain_and_requested_targets() {
        let contract = "contracts/token/Cargo.toml";
        let a = inspect(&[
            ("Cargo.toml", "[workspace]\nmembers=['contracts/*']\n[workspace.dependencies]\nsoroban-sdk='22.0.0'"),
            (contract, "[package]\nname='token'\nrust-version='1.81'\n[dependencies]\nsoroban-sdk.workspace=true"),
            ("rust-toolchain.toml", "[toolchain]\nchannel='1.85.0'\ntargets=['wasm32v1-none']"),
            (".cargo/config.toml", "[build]\ntarget='wasm32-unknown-unknown'"),
        ]);
        assert!(a.has("manifest", "Cargo", "workspace", "Cargo.toml"));
        assert!(a.has("dependency", "soroban-sdk", "22.0.0", "Cargo.toml"));
        assert!(a.has("dependency", "soroban-sdk", "workspace", contract));
        assert!(a.needs("cargo", None, contract));
        assert!(a.needs("rustc", Some(">=1.81"), contract));
        assert!(a.needs("rustc", Some("1.85.0"), "rust-toolchain.toml"));
        assert!(a.needs("wasm32v1-none", None, "rust-toolchain.toml"));
        assert!(a.needs("wasm32-unknown-unknown", None, ".cargo/config.toml"));
        assert!(!a
            .requirements
            .iter()
            .any(|r| matches!(r.tool.as_str(), "node" | "stellar")));
    }

    #[test]
    fn nested_frontend_keeps_versions_and_safe_script_invocations() {
        let app = "apps/web/package.json";
        let a = inspect(&[(
            app,
            r#"{
            "packageManager":"pnpm@9.8.0+sha512.deadbeef","engines":{"node":">=20"},
            "dependencies":{"@stellar/stellar-sdk":"^13.0.0","@stellar/freighter-api":"4"},
            "devDependencies":{"typescript":"~5.7.0"},"scripts":{"test":"echo PRIVATE","postinstall":"echo PRIVATE"}
        }"#,
        )]);
        assert!(a.has("dependency", "@stellar/stellar-sdk", "^13.0.0", app));
        assert!(a.has("dependency", "@stellar/freighter-api", "4", app));
        assert!(a.has("dependency", "typescript", "~5.7.0", app));
        assert!(a.needs("node", Some(">=20"), app));
        assert!(a.needs("pnpm", Some("9.8.0"), app));
        assert!(a.has("command", "test", "pnpm run test", app));
        assert_eq!(a.requirements.len(), 2);
        assert!(!serde_json::to_string(&a).unwrap().contains("PRIVATE"));
    }

    #[test]
    fn nested_integration_tests_use_the_workspace_manager_without_lookalikes() {
        let app = "apps/web/package.json";
        let api = "apps/api/package.json";
        let a = inspect(&[
            ("pnpm-lock.yaml", ""),
            (
                app,
                r#"{"scripts":{
                "test:unit":"vitest run unit",
                "test:e2e":"playwright test",
                "test:integration":"vitest run integration --token=PRIVATE",
                "test:integration:local":"vitest run PRIVATE",
                "pretest:integration":"echo PRIVATE",
                "verify":"pnpm run test:integration"
            }}"#,
            ),
            (api, r#"{"scripts":{"test:integration":["PRIVATE"]}}"#),
        ]);
        let mut commands: Vec<_> = a
            .evidence
            .iter()
            .filter(|e| e.kind == "command")
            .map(|e| (e.name.as_str(), e.value.as_str(), e.path.as_str()))
            .collect();
        commands.sort_unstable();
        assert_eq!(
            commands,
            [
                ("test:e2e", "pnpm run test:e2e", app),
                ("test:integration", "pnpm run test:integration", app),
                ("test:unit", "pnpm run test:unit", app),
                ("verify", "pnpm run verify", app),
            ]
        );
        assert!(!serde_json::to_string(&a).unwrap().contains("PRIVATE"));

        // Without a known manager the script name stands in for the command.
        let a = inspect(&[(app, r#"{"scripts":{"test:integration":"vitest"}}"#)]);
        assert!(a.has(
            "command",
            "test:integration",
            "scripts.test:integration",
            app
        ));
    }

    #[test]
    fn untrusted_config_never_echoes_raw_values_or_parser_errors() {
        let a = inspect(&[
            (".env.example", "VITE_NETWORK=testnet\nVITE_RPC_URL=https://PRIVATE@host/token\nSECRET=PRIVATE"),
            ("stellar.toml","HORIZON_URL='https://PRIVATE.example/path'\nNETWORK_PASSPHRASE='PRIVATE'"),
            ("package.json",r#"{"engines":{"node":"20 && echo PRIVATE"},"dependencies":{"stellar-sdk":"git+https://PRIVATE@host"}}"#),
            ("bad/Cargo.toml","[dependencies]\nsoroban-sdk=PRIVATE"),
            ("bad/package.json",r#"{"PRIVATE"#),
            (".github/workflows/ci.yml","- run: cargo test --workspace && echo PRIVATE\n- run: stellar contract build --source PRIVATE"),
        ]);
        assert!(a.has("network", "network", "testnet", ".env.example"));
        assert!(a.has("config", "RPC", "configured", ".env.example"));
        assert!(a.has("config", "Horizon", "configured", "stellar.toml"));
        assert!(a.needs("stellar", None, ".github/workflows/ci.yml"));
        assert!(a.has(
            "command",
            "test",
            "cargo test --workspace",
            ".github/workflows/ci.yml"
        ));
        assert!(a.warnings.iter().any(|w| w.contains("bad/Cargo.toml")));
        assert!(a.warnings.iter().any(|w| w.contains("bad/package.json")));
        assert!(!serde_json::to_string(&a).unwrap().contains("PRIVATE"));
    }

    #[test]
    fn docs_and_project_names_supply_no_dependency_or_local_requirement() {
        let a = inspect(&[
            (
                "Cargo.toml",
                "[package]\nname='stellar-sdk'\n# soroban-sdk='23'",
            ),
            (
                "README.md",
                "An example with soroban-sdk and @stellar/stellar-sdk. Try stellar contract build.",
            ),
            (
                "package.json",
                r#"{"name":"@stellar/freighter-api","description":"@stellar/stellar-sdk"}"#,
            ),
        ]);
        assert!(a.has("hint", "soroban-sdk", "mentioned", "README.md"));
        assert!(!a.evidence.iter().any(|e| e.kind == "dependency"));
        assert!(!a
            .requirements
            .iter()
            .any(|r| r.tool == "stellar" || r.tool.starts_with("wasm32")));
    }

    #[test]
    fn workflow_prefixes_preserve_manager_syntax_targets_and_known_networks() {
        let ci = ".github/workflows/test.yml";
        let a = inspect(&[
            (ci, "  - run: |\n      npm ci\n      npm test\n      cargo build --target=wasm32v1-none\n      stellar contract build --network=testnet\n"),
            ("stellar.json",r#"{"network":"mainnet","rpcUrl":"https://example.invalid"}"#),
            ("web/bun.lockb",""),
            ("web/package.json",r#"{"scripts":{"test":"bun test"}}"#),
        ]);
        assert!(a.has("command", "test", "npm test", ci));
        assert!(!a.has("command", "ci", "npm run ci", ci));
        assert!(a.needs("wasm32v1-none", None, ci));
        assert!(a.has("network", "network", "testnet", ci));
        assert!(a.has("network", "network", "mainnet", "stellar.json"));
        assert!(!a.needs("node", None, "web/package.json"));
    }

    #[test]
    fn nested_network_profiles_and_ci_toolchains_are_explicit_evidence() {
        let config = "contracts/.stellar/network/sandbox.toml";
        let ci = ".github/workflows/contract.yaml";
        let a = inspect(&[
            (config, "rpc_url = 'https://PRIVATE.invalid'\nnetwork_passphrase='Test SDF Network ; September 2015'"),
            (ci, "- uses: dtolnay/rust-toolchain@1.85.0\n  with:\n    targets: wasm32v1-none\n- run: stellar contract build"),
            ("contracts/.stellar/identity/stellar.toml", "network='mainnet'"),
        ]);
        assert!(a.has("config", "RPC", "configured", config));
        assert!(a.has("network", "network", "testnet", config));
        assert!(a.needs("rustc", Some("1.85.0"), ci));
        assert!(a.needs("wasm32v1-none", None, ci));
        let encoded = serde_json::to_string(&a).unwrap();
        assert!(!encoded.contains("PRIVATE") && !encoded.contains("mainnet"));
    }

    #[test]
    fn never_turns_format_checks_into_a_write_command_or_exposes_arguments() {
        let ci = ".github/workflows/checks.yaml";
        let a = inspect(&[(ci, "- run: cargo fmt --all -- --check\n- run: cargo fmt --manifest-path PRIVATE -- --check\n- run: cargo fmt\n- run: cargo test --package PRIVATE\n")]);
        assert!(a.has("command", "fmt", "cargo fmt --all -- --check", ci));
        assert_eq!(a.evidence.iter().filter(|e| e.kind == "command").count(), 1);
        assert!(!serde_json::to_string(&a).unwrap().contains("PRIVATE"));
    }

    #[test]
    fn bounds_distinct_findings_and_deduplicates_resolved_commands() {
        let toolchains = (0..1500)
            .map(|n| format!("node-version: {n}\n"))
            .collect::<String>();
        let a = inspect(&[
            (".github/workflows/test.yml", &toolchains),
            (
                "package.json",
                r#"{"packageManager":"npm@10","scripts":{"lint":"npm run lint"}}"#,
            ),
        ]);
        assert_eq!(a.warnings.len(), 1);
        assert!(a.requirements.len() <= 128);
        assert_eq!(
            a.evidence
                .iter()
                .filter(|e| e.value == "npm run lint")
                .count(),
            1
        );
    }

    #[test]
    fn mixed_checkout_preserves_conflicting_declarations_and_nested_managers() {
        let a = inspect(&[
            (
                "a/package.json",
                r#"{"engines":{"node":"18"},"scripts":{"lint":"eslint ."}}"#,
            ),
            ("a/yarn.lock", ""),
            (
                "b/package.json",
                r#"{"engines":{"node":">=20"},"scripts":{"lint":"eslint ."}}"#,
            ),
            ("b/bun.lock", ""),
            (
                "contract/Cargo.toml",
                "[dependencies]\ncontract={package='soroban-sdk',version='23'}",
            ),
        ]);
        assert!(a.needs("node", Some("18"), "a/package.json"));
        assert!(a.needs("node", Some(">=20"), "b/package.json"));
        assert!(a.has("command", "lint", "yarn run lint", "a/package.json"));
        assert!(a.has("command", "lint", "bun run lint", "b/package.json"));
        assert!(a.has("dependency", "soroban-sdk", "23", "contract/Cargo.toml"));
    }

    /// Dotted keys and inline tables multiply: a few KB can hold thousands of nested tables.
    fn hostile(levels: usize) -> String {
        let key = ["a"; 79].join(".");
        format!(
            "{}a=1{}\n",
            format!("{key}={{").repeat(levels),
            "}".repeat(levels)
        )
    }

    const TOML_PATHS: [&str; 6] = [
        "Cargo.toml",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config.toml",
        "stellar.toml",
        ".soroban/network/testnet.toml",
    ];

    /// The bad file yields one warning and the rest of the scan still counts.
    fn assert_too_deep(path: &str, text: &str) {
        let good = "ok/Cargo.toml";
        let a = inspect(&[(path, text), (good, "[dependencies]\nsoroban-sdk='22'")]);
        assert_eq!(
            a.warnings,
            [format!("Could not parse {path}: nesting is too deep")],
            "{}",
            &text[..text.len().min(80)]
        );
        assert!(a.has("dependency", "soroban-sdk", "22", good));
        assert!(a.evidence.iter().all(|e| e.path == good));
    }

    // An overflow aborts the whole test process, so reaching the assertions matters too.
    #[test]
    fn deeply_nested_toml_is_a_warning_for_every_toml_path() {
        for path in TOML_PATHS {
            assert_too_deep(path, &format!("[package]\nname='x'\n{}", hostile(20)));
        }
        let root = "a".to_owned() + &".a".repeat(78);
        for text in [
            format!("{root} = {}{}", "[".repeat(79), "]".repeat(79)),
            format!("[{root}]\n{}", hostile(20)),
            format!("[[{root}]]\n{}", hostile(20)),
        ] {
            assert_too_deep("Cargo.toml", &text);
        }
    }

    /// Half the 1 MiB main thread of Windows, also in an unoptimized build.
    #[test]
    fn deepest_accepted_toml_fits_a_small_stack() {
        let mut files = Vec::new();
        for keys in 1..=20 {
            let path = |n: usize| vec!["a"; n].join(".");
            let key = path(keys);
            let headers: String = (1..=keys).map(|n| format!("[[{}]]\n", path(n))).collect();
            for (open, close) in [("[", "]"), ("{", "}")] {
                let text = |levels: usize| {
                    let inner = if open == "{" {
                        format!("{open}{key}=")
                    } else {
                        open.to_owned()
                    };
                    format!(
                        "{headers}{key}={}1{}\n",
                        inner.repeat(levels),
                        close.repeat(levels)
                    )
                };
                let fits = |n: &usize| nesting::toml(&text(*n)) <= MAX_NESTING;
                if let Some(levels) = (0..=MAX_NESTING).rev().find(fits) {
                    files.push((format!("{open}{keys}/Cargo.toml"), text(levels)));
                }
            }
        }
        assert!(files.len() > 20);
        assert!(files.iter().any(|(_, s)| nesting::toml(s) == MAX_NESTING));
        let scan = move || {
            let report = analyze(&files);
            assert_eq!(report.warnings, [""; 0]);
            assert_eq!(report.evidence.len(), files.len());
        };
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(scan)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn strings_and_comments_cannot_hide_nesting() {
        for before in [
            "s = \"\\\\\"\n",
            "s = \"\\\"\"\n",
            "s = \"\"\n",
            "s = 'C:\\'\n",
            "s = \"'\"\n",
            "s = '\"'\n",
            "s = \"#\"\n",
            "s = \"\"\"a\"\"\"\"\n",
            "s = \"\"\"a\"\"\"\"\"\n",
            "s = \"\"\"\\\"\"\"\"\n",
            "s = \"\"\"\n\"\n\"\"\"\n",
            "s = '''a''''\n",
            "s = '''a'''''\n",
            "s = '''\\'''\n",
            "s = [\"\"\"a\"\"\"\", { ",
            "s = ['''a''''', { ",
            "# it's a \"comment\n",
            "# '''\n",
            "# \"\"\"\r\n",
            "\"quoted # key\" = 1\n",
            "'a\"b' = 1\n",
            "\"#\".",
            "'\"'.",
            "\u{feff}\"#\".",
            // Invalid documents are parsed to the end for error recovery.
            "a\"b = 1\n",
            "s = \"unterminated\n",
            "s = 'unterminated\n",
            "# comment\r",
            "s = }]\n",
        ] {
            assert_too_deep("Cargo.toml", &format!("{before}{}", hostile(20)));
        }
    }

    #[test]
    fn realistic_manifests_are_not_mistaken_for_deep_nesting() {
        let workspace = r#"
cargo-features = ["profile-rustflags"]
[workspace]
members = ["contracts/*", "crates/{a,b}"]
resolver = "2"
[workspace.package]
rust-version = "1.84.0"
[workspace.dependencies]
soroban-sdk = { version = "22.0.7", features = ["testutils", "alloc"], default-features = false }
serde = { version = "1.0.210", features = ["derive"] }
[workspace.lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(kani)', 'cfg(feature, values("a", "b"))'] }
[profile.release.package."*"]
opt-level = "z"
[workspace.metadata.release.nested.settings]
published = 2026-11-24T16:00:00.123Z
matrix = [[1.5, 2.25, 3.125], [4.5, 5.5, 6.5]]
hooks = [{ run = ["a.b.c", "[[[[{{{{"], env = { A = "1.2.3.4" } }]
"#;
        let package = r#"
[package]
name = "token"
rust-version.workspace = true
description = """
Uses "quotes", [brackets] and {braces}: a.b.c.d.e.f.g.h.i.j.k.l.m.n.o.p.q.r.s.t.u.v.w.x.y.z
[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[["""
[[bin]]
name = "cli" # [[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[
[target.'cfg(windows)'.dependencies]
stellar-xdr = "22.1"
[target.'cfg(target_arch = "wasm32")'.dependencies.soroban-token-sdk]
git = "https://example.invalid/a.git"
[target.x86_64-unknown-linux-gnu.dev-dependencies]
soroban-sdk = { workspace = true, features = ["testutils"] }
[package.metadata.docs.rs.playground.options]
targets = ["x86_64-unknown-linux-gnu"]
"#;
        let a = inspect(&[
            ("Cargo.toml", workspace),
            ("c/Cargo.toml", package),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = \"1.84.0\"\ncomponents = [\"clippy\"]\ntargets = [\"wasm32v1-none\"]\n",
            ),
            (
                ".cargo/config.toml",
                "[alias]\nx = [\"run\", \"--\"]\n[target.'cfg(all())']\nrustflags = [\"-C\", \"a.b\"]\n[build]\ntarget = [\"wasm32-unknown-unknown\"]\n",
            ),
            (
                "stellar.toml",
                "[network]\nrpc_url = \"https://example.invalid\"\nnetwork_passphrase = \"Test SDF Network ; September 2015\"\n",
            ),
        ]);
        assert_eq!(a.warnings, [""; 0]);
        assert!(a.has("dependency", "soroban-sdk", "22.0.7", "Cargo.toml"));
        assert!(a.needs("rustc", Some(">=1.84.0"), "Cargo.toml"));
        for (name, value) in [
            ("stellar-xdr", "22.1"),
            ("soroban-token-sdk", "git"),
            ("soroban-sdk", "workspace"),
        ] {
            assert!(a.has("dependency", name, value, "c/Cargo.toml"), "{name}");
        }
        assert!(a.needs("rustc", Some("1.84.0"), "rust-toolchain.toml"));
        assert!(a.needs("wasm32v1-none", None, "rust-toolchain.toml"));
        assert!(a.needs("wasm32-unknown-unknown", None, ".cargo/config.toml"));
        assert!(a.has("config", "RPC", "configured", "stellar.toml"));
        assert!(a.has("network", "network", "testnet", "stellar.toml"));
        assert_eq!((a.evidence.len(), a.requirements.len()), (12, 7));
    }

    #[test]
    fn documentation_hints_match_whole_words() {
        let hints = |text: &str| {
            inspect(&[("README.md", text)])
                .evidence
                .into_iter()
                .map(|e| e.name)
                .collect::<Vec<_>>()
        };
        for text in [
            "We support horizontal scaling.",
            "Horizons, freighters and microsorobans.",
            "stellar clients and stellar rpcs",
            "mystellar-sdk2",
        ] {
            assert_eq!(hints(text), [""; 0], "{text}");
        }
        for (text, expected) in [
            ("Horizontal scaling, then Horizon.", &["horizon"][..]),
            ("Query https://horizon.stellar.org", &["horizon"]),
            ("Set HORIZON_URL", &["horizon"]),
            ("Connect Freighter's wallet", &["freighter"]),
            ("使用horizon服务", &["horizon"]),
            (
                "Use the Stellar CLI with a Stellar RPC.",
                &["stellar cli", "stellar rpc"],
            ),
            ("`soroban-sdk`", &["soroban-sdk", "soroban"]),
            (
                "@stellar/stellar-sdk",
                &["stellar-sdk", "@stellar/stellar-sdk"],
            ),
        ] {
            assert_eq!(hints(text), expected, "{text}");
        }
    }

    #[test]
    fn workflow_values_ignore_trailing_comments() {
        let ci = ".github/workflows/ci.yml";
        let a = inspect(&[(
            ci,
            "- uses: dtolnay/rust-toolchain@1.85.0 # pinned\n  with:\n    targets: wasm32v1-none # contract\n- with:\n    node-version: 20 # LTS\n- with:\n    node-version: '22' # current\n- env:\n    RPC_URL: # unset\n",
        )]);
        assert!(a.needs("rustc", Some("1.85.0"), ci));
        assert!(a.needs("wasm32v1-none", None, ci));
        assert!(a.needs("node", Some("20"), ci));
        assert!(a.needs("node", Some("22"), ci));
        assert!(!a.evidence.iter().any(|e| e.kind == "config"));
    }

    #[test]
    fn workflow_run_block_ends_at_sibling_keys() {
        let ci = ".github/workflows/ci.yml";
        let a = inspect(&[(
            ci,
            "steps:\n  - run: |\n      npm test\n    env:\n      STELLAR_NETWORK: testnet\n  - name: build\n    run: |\n      stellar contract build\n    env:\n      RPC_URL: https://example.invalid\n",
        )]);
        assert!(a.has("command", "test", "npm test", ci));
        assert!(a.has("command", "build", "stellar contract build", ci));
        assert!(a.has("network", "network", "testnet", ci));
        assert!(a.has("config", "RPC", "configured", ci));
    }
}
