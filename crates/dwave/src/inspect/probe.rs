//! Optional local checks. Repository data never supplies a program or an argument.
use serde::Serialize;
use std::{
    collections::HashMap,
    env,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use wave_core::inspect::stack::Requirement;

#[derive(Debug, Serialize)]
pub struct Check {
    pub tool: String,
    pub version: Option<String>,
    pub path: String,
    pub status: String,
    pub installed: Option<String>,
}

type Output = Result<String, &'static str>;

pub fn check(requirements: &[Requirement], enabled: bool) -> Vec<Check> {
    let search = std::cell::OnceCell::new();
    with_probe(requirements, enabled, |tool| {
        let search = search.get_or_init(search_path).as_ref().ok_or("unknown")?;
        run(tool, search)
    })
}

fn with_probe(
    requirements: &[Requirement],
    enabled: bool,
    mut run: impl FnMut(&str) -> Output,
) -> Vec<Check> {
    let mut results = HashMap::new();
    requirements
        .iter()
        .map(|r| {
            let (status, installed) = if !enabled {
                ("unchecked", None)
            } else {
                match r.tool.as_str() {
                    tool @ ("rustc" | "cargo" | "stellar" | "node" | "npm" | "pnpm" | "yarn"
                    | "bun") => {
                        let output = results.entry(tool).or_insert_with(|| run(tool));
                        match output {
                            Ok(raw) => version_check(tool, raw, r.version.as_deref()),
                            Err(status) => (*status, None),
                        }
                    }
                    target if target.starts_with("wasm32-") || target == "wasm32v1-none" => {
                        let output = results.entry("rustup").or_insert_with(|| run("rustup"));
                        target_check(target, output)
                    }
                    _ => ("unknown", None),
                }
            };
            Check {
                tool: r.tool.clone(),
                version: r.version.clone(),
                path: r.path.clone(),
                status: status.into(),
                installed,
            }
        })
        .collect()
}

fn target_check(target: &str, output: &Output) -> (&'static str, Option<String>) {
    let Ok(list) = output else {
        return ("unknown", None);
    };
    // Only infer absence from a successful, recognizable installed-target list.
    if list.is_empty()
        || !list.lines().all(|line| {
            line.contains('-')
                && line
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        })
    {
        return ("unknown", None);
    }
    if list.lines().any(|line| line == target) {
        ("satisfied", Some(target.to_owned()))
    } else {
        ("missing", None)
    }
}

fn numeric(s: &str) -> Option<([u32; 3], usize)> {
    let mut numbers = [0; 3];
    let mut count = 0;
    for part in s.split('.') {
        if part.len() > 8 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *numbers.get_mut(count)? = part.parse().ok()?;
        count += 1;
    }
    Some((numbers, count))
}

fn version_check(tool: &str, raw: &str, required: Option<&str>) -> (&'static str, Option<String>) {
    let token = match tool {
        "rustc" | "cargo" | "stellar" => raw
            .strip_prefix(tool)
            .and_then(|s| s.strip_prefix(' '))
            .and_then(|s| s.split_ascii_whitespace().next()),
        "node" => raw.trim().strip_prefix('v'),
        _ => Some(raw.trim()),
    };
    let Some(token) = token else {
        return ("unknown", None);
    };
    let (number, suffix) = token.split_once('-').unwrap_or((token, "stable"));
    // Beta toolchains are numbered, such as `1.87.0-beta.4`.
    let channel = match suffix.strip_prefix("beta.") {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => "beta",
        _ => suffix,
    };
    if number != token
        && (!matches!(tool, "rustc" | "cargo") || !matches!(channel, "nightly" | "beta"))
    {
        return ("unknown", None);
    }
    let Some((version, 3)) = numeric(number) else {
        return ("unknown", None);
    };
    let status = match required {
        None => "satisfied",
        Some(want) => match matches_version(want, version, channel, tool) {
            Some(true) => "satisfied",
            Some(false) => "mismatch",
            None => "unknown",
        },
    };
    (status, Some(token.to_owned()))
}

// Deliberately narrow: don't guess the meaning of compound ranges or dated channels.
fn matches_version(want: &str, actual: [u32; 3], channel: &str, tool: &str) -> Option<bool> {
    if matches!(tool, "rustc" | "cargo") && matches!(want, "stable" | "nightly" | "beta") {
        return Some(want == channel);
    }
    if channel != "stable" {
        return None;
    }
    let op = [">=", "<=", ">", "<", "=", ""]
        .into_iter()
        .find(|op| want.starts_with(op))?;
    let value = want[op.len()..].trim();
    let (expected, len) = numeric(value.strip_prefix('v').unwrap_or(value))?;
    Some(match op {
        ">=" => actual >= expected,
        "<" => actual < expected,
        ">" => actual[..len] > expected[..len],
        "<=" => actual[..len] <= expected[..len],
        _ => actual[..len] == expected[..len],
    })
}

struct SearchPath {
    project: Option<PathBuf>,
    dirs: Vec<PathBuf>,
}

// Never use an implicit PATH search (on Windows that can include the calling directory).
// Exclude the project tree, but allow e.g. ~/.cargo/bin when called from home.
fn search_path() -> Option<SearchPath> {
    let cwd = env::current_dir().ok()?.canonicalize().ok()?;
    let project = cwd
        .ancestors()
        .find(|p| p.parent().is_some() && p.join(".git").exists());
    let path = env::var_os("PATH")?;
    let dirs = env::split_paths(&path)
        .filter(|p| allowed_directory(p, &cwd, project))
        .filter(|p| {
            p.canonicalize()
                .is_ok_and(|dir| allowed_directory(&dir, &cwd, project))
        })
        .collect();
    Some(SearchPath {
        project: project.map(Path::to_owned),
        dirs,
    })
}

fn allowed_directory(dir: &Path, cwd: &Path, project: Option<&Path>) -> bool {
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = dir.components().next() {
        use std::path::Prefix;
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return false;
        }
    }
    dir.is_absolute()
        && dir != cwd
        && !project.is_some_and(|root| dir.starts_with(root))
        && !dir
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case("node_modules"))
}

fn run(tool: &str, search: &SearchPath) -> Output {
    for dir in &search.dirs {
        let bin = dir.join(format!("{tool}{}", env::consts::EXE_SUFFIX));
        if bin.is_file() {
            let real = bin.canonicalize().map_err(|_| "unknown")?;
            if search.project.as_ref().is_some_and(|p| real.starts_with(p)) {
                return Err("unknown");
            }
            // Keep the original executable name for multi-call binaries such as rustup.
            return execute(&bin, tool, &search.dirs);
        }
        #[cfg(windows)]
        if ["cmd", "bat", "ps1"]
            .iter()
            .any(|ext| bin.with_extension(ext).is_file())
        {
            // Never invoke a shell. Standard npm launchers have adjacent package metadata.
            if matches!(tool, "npm" | "pnpm" | "yarn" | "bun") {
                let package = dir.join("node_modules").join(tool).join("package.json");
                let file = std::fs::File::open(package).map_err(|_| "unknown")?;
                let json: serde_json::Value =
                    serde_json::from_reader(file.take(64 * 1024)).map_err(|_| "unknown")?;
                if json["name"] == tool {
                    return json["version"].as_str().map(str::to_owned).ok_or("unknown");
                }
            }
            return Err("unknown");
        }
    }
    Err("missing")
}

fn execute(bin: &Path, tool: &str, dirs: &[PathBuf]) -> Output {
    // Run from the filesystem root so project manifests cannot trigger version switching.
    let mut cmd = Command::new(bin);
    cmd.current_dir(bin.ancestors().last().ok_or("unknown")?)
        .env_clear()
        .env("PATH", env::join_paths(dirs).map_err(|_| "unknown")?)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("COREPACK_ENABLE_NETWORK", "0")
        .env("COREPACK_ENABLE_PROJECT_SPEC", "0")
        .env("COREPACK_DEFAULT_TO_LATEST", "0")
        .env("COREPACK_ENV_FILE", "0")
        .env("npm_config_offline", "true")
        .env("npm_config_update_notifier", "false")
        .env("YARN_ENABLE_NETWORK", "0")
        .env("YARN_IGNORE_PATH", "1");
    for key in [
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "LOCALAPPDATA",
        "APPDATA",
        "RUSTUP_HOME",
        "CARGO_HOME",
    ] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    if tool == "rustup" {
        cmd.args(["target", "list", "--installed"]);
    } else {
        cmd.arg("--version");
    }
    bounded_output(cmd, Duration::from_secs(3))
}

// Read concurrently with the timeout: filling the pipe or keeping it open in a
// descendant must not hang the report. Never forward stderr or failed output.
fn bounded_output(mut cmd: Command, timeout: Duration) -> Output {
    const LIMIT: u64 = 4096;
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "unknown")?;
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    let reader = thread::Builder::new().spawn(move || {
        let mut text = String::new();
        if stdout.take(LIMIT + 1).read_to_string(&mut text).is_ok() && text.len() <= LIMIT as usize
        {
            let _ = tx.send(text);
        }
    });
    while reader.is_ok() && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|_| "unknown")
            }
            Ok(Some(_)) => return Err("unknown"),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("unknown")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(tool: &str, version: Option<&str>) -> Requirement {
        Requirement {
            tool: tool.into(),
            version: version.map(str::to_owned),
            path: "app/package.json".into(),
        }
    }

    #[test]
    fn search_keeps_home_tools_but_excludes_relative_and_project_paths() {
        let home = env::current_dir().unwrap();
        let repo = home.join("project");
        assert!(allowed_directory(&home.join(".cargo/bin"), &home, None));
        assert!(!allowed_directory(&home, &home, None));
        assert!(!allowed_directory(Path::new("bin"), &home, None));
        assert!(!allowed_directory(
            &repo.join("bin"),
            &repo.join("web"),
            Some(&repo)
        ));
        assert!(!allowed_directory(
            &repo.join("node_modules/.bin"),
            &home,
            None
        ));
    }

    #[test]
    fn process_output_is_bounded_and_timed_out() {
        // Reuse this test executable so CI needs no installed tools or shell.
        if let Ok(mode) = env::var("DWAVE_TEST_PROBE_CHILD") {
            match mode.as_str() {
                "overflow" => println!("{}", "x".repeat(4097)),
                "slow" => thread::sleep(Duration::from_secs(5)),
                _ => println!("fixture"),
            }
            return;
        }
        let run = |mode, timeout| {
            let mut cmd = Command::new(env::current_exe().unwrap());
            cmd.args(["--nocapture", "process_output_is_bounded_and_timed_out"])
                .env("DWAVE_TEST_PROBE_CHILD", mode);
            bounded_output(cmd, timeout)
        };
        assert!(run("small", Duration::from_secs(3))
            .unwrap()
            .contains("fixture"));
        assert_eq!(run("overflow", Duration::from_secs(3)), Err("unknown"));
        assert_eq!(run("slow", Duration::from_millis(100)), Err("unknown"));
    }

    #[test]
    fn runs_only_requested_queries_once_and_keeps_conflicting_declarations() {
        let needs = [
            need("node", Some(">=20")),
            need("node", Some("18")),
            need("node", Some(">=20 <23 || ^24")),
            need("npm", None),
            need("yarn", None),
            need("bin/package-script", None),
        ];
        let off = with_probe(&needs, false, |_| panic!("not opted in"));
        assert_eq!(off.len(), needs.len());
        assert!(off
            .iter()
            .all(|c| c.status == "unchecked" && c.installed.is_none()));
        let mut calls = vec![];
        let checks = with_probe(&needs, true, |name| {
            calls.push(name.to_owned());
            match name {
                "node" => Ok("v20.1.3\n".into()),
                "npm" => Err("missing"),
                "yarn" => Err("unknown"),
                _ => panic!("unexpected command"),
            }
        });
        assert_eq!(calls, ["node", "npm", "yarn"]);
        assert_eq!(
            checks.iter().map(|c| c.status.as_str()).collect::<Vec<_>>(),
            [
                "satisfied",
                "mismatch",
                "unknown",
                "missing",
                "unknown",
                "unknown"
            ]
        );
        assert_eq!(checks[1].installed.as_deref(), Some("20.1.3"));
        assert_eq!(checks[1].path, "app/package.json");
    }

    #[test]
    fn target_query_distinguishes_unavailable_rustup_and_absent_target() {
        let needs = [
            need("wasm32v1-none", None),
            need("wasm32-unknown-unknown", None),
        ];
        let mut calls = 0;
        let checks = with_probe(&needs, true, |name| {
            assert_eq!(name, "rustup");
            calls += 1;
            Ok("x86_64-unknown-linux-gnu\nwasm32v1-none\n".into())
        });
        assert_eq!(calls, 1);
        assert_eq!(checks[0].status, "satisfied");
        assert_eq!(checks[1].status, "missing");
        for result in [
            Err("missing"),
            Ok(String::new()),
            Ok("error: failed".into()),
        ] {
            assert!(with_probe(&needs, true, |_| result.clone())
                .iter()
                .all(|c| c.status == "unknown"));
        }
    }

    #[test]
    fn versions_are_compared_numerically_and_never_echo_untrusted_output() {
        for (tool, required, output, status, installed) in [
            (
                "rustc",
                Some(">=1.90"),
                "rustc 1.100.0 (secret)",
                "satisfied",
                Some("1.100.0"),
            ),
            (
                "rustc",
                Some("stable"),
                "rustc 1.86.0-nightly",
                "mismatch",
                Some("1.86.0-nightly"),
            ),
            (
                "rustc",
                Some("beta"),
                "rustc 1.87.0-beta.4 (secret)",
                "satisfied",
                Some("1.87.0-beta.4"),
            ),
            (
                "cargo",
                Some("stable"),
                "cargo 1.87.0-beta.12",
                "mismatch",
                Some("1.87.0-beta.12"),
            ),
            (
                "rustc",
                Some("beta"),
                "rustc 1.87.0-beta.secret",
                "unknown",
                None,
            ),
            (
                "cargo",
                Some("1.75.0"),
                "cargo 1.75.1",
                "mismatch",
                Some("1.75.1"),
            ),
            (
                "stellar",
                None,
                "stellar 23.0.0\nsecret",
                "satisfied",
                Some("23.0.0"),
            ),
            ("bun", None, "1.0.0-secret", "unknown", None),
            ("pnpm", None, "secret 2.3.4", "unknown", None),
            (
                "node",
                Some(">=20"),
                "v20.0.0\x1b[1msecret",
                "unknown",
                None,
            ),
        ] {
            let checks = with_probe(&[need(tool, required)], true, |_| Ok(output.into()));
            assert_eq!(checks[0].status, status, "{tool}");
            assert_eq!(checks[0].installed.as_deref(), installed);
            assert!(!serde_json::to_string(&checks).unwrap().contains("secret"));
        }
    }
}
