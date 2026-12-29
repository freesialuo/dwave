//! `dwave completions`: each generated script is loaded into its real shell
//! the way docs/commands.md describes, then asked to complete command lines.

use std::{
    fs,
    io::ErrorKind,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

const DWAVE: &str = env!("CARGO_BIN_EXE_dwave");

/// Command lines to complete, each with a candidate that must be offered.
/// A trailing space completes a new word.
const LINES: &[(&str, &str)] = &[
    ("dwave rep", "repos"),
    ("dwave repo ", "inspect"),
    ("dwave repo inspect --lo", "--local"),
    ("dwave repos --tri", "--triage"),
    ("dwave repos --prog", "--program"),
    ("dwave issue show --cl", "--classify"),
    ("dwave awards d", "diff"),
    ("dwave comp", "completions"),
];

/// A scratch directory whose config file is invalid, so any command that
/// loads the configuration fails.
fn scratch(name: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "completions-{name}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("config.toml"), "not toml").unwrap();
    root
}

fn command(program: &str, root: &PathBuf) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .env("DWAVE_CONFIG", root.join("config.toml"))
        .env("DWAVE_DB", root.join("cache.db"))
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN");
    command
}

fn stdout(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{}: {stderr}", out.status);
    assert_eq!(stderr, "");
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn assert_untouched(root: &PathBuf) {
    let files: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(files, ["config.toml"], "no cache or other file is created");
}

/// Runs `harness` in `shell`, which prints one line of space-separated
/// candidates per argument. Returns early when the shell is not installed.
fn assert_completes(shell: &str, args: &[&str], harness: &str) {
    let root = scratch(shell);
    let out = command(shell, &root)
        .args(args)
        .arg(harness)
        .env("DWAVE_BIN", DWAVE)
        .env(
            "DWAVE_LINES",
            LINES
                .iter()
                .map(|(line, _)| *line)
                .collect::<Vec<_>>()
                .join("|"),
        )
        .output();
    let out = match out {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("skipped: {shell} is not installed");
            return;
        }
        out => out.unwrap(),
    };
    let stdout = stdout(&out);
    let offered: Vec<_> = stdout.lines().collect();
    assert_eq!(offered.len(), LINES.len(), "{stdout}");
    for ((line, expected), offered) in LINES.iter().zip(offered) {
        assert!(
            offered.split_whitespace().any(|word| word == *expected),
            "{shell}: {line:?} offered {offered:?}, not {expected:?}"
        );
    }
    assert_untouched(&root);
}

#[test]
fn scripts_print_without_reading_config_or_creating_a_cache() {
    for (shell, registration) in [
        ("bash", "complete -F _dwave"),
        (
            "powershell",
            "Register-ArgumentCompleter -Native -CommandName 'dwave'",
        ),
    ] {
        let root = scratch("print");
        let plain = command(DWAVE, &root)
            .args(["completions", shell])
            .output()
            .unwrap();
        let script = stdout(&plain);
        for expected in [registration, "inspect", "--triage", "--program"] {
            assert!(script.contains(expected), "{shell}: {expected}");
        }
        // The script is never wrapped in an envelope.
        let json = command(DWAVE, &root)
            .args(["--json", "completions", shell])
            .output()
            .unwrap();
        assert_eq!(stdout(&json), script);
        assert_untouched(&root);
    }
}

#[test]
fn an_unsupported_shell_is_a_usage_error() {
    let root = scratch("unsupported");
    for args in [&["completions", "tcsh"][..], &["completions"]] {
        let out = command(DWAVE, &root).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
    }
    assert_untouched(&root);
}

// On Windows, `bash` can resolve to the WSL launcher rather than a shell.
#[cfg(unix)]
#[test]
fn bash_loads_the_script_and_completes() {
    assert_completes(
        "bash",
        &["--noprofile", "--norc", "-c"],
        r#"
        eval "$("$DWAVE_BIN" completions bash)" || exit 1
        complete -p dwave >/dev/null || exit 1
        IFS='|' read -ra lines <<< "$DWAVE_LINES"
        for line in "${lines[@]}"; do
            COMP_WORDS=($line)
            [[ $line == *' ' ]] && COMP_WORDS+=('')
            COMP_CWORD=$((${#COMP_WORDS[@]} - 1))
            COMPREPLY=()
            _dwave dwave "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD - 1]}"
            echo "${COMPREPLY[*]}"
        done
        "#,
    );
}

#[test]
fn powershell_loads_the_script_and_completes() {
    assert_completes(
        "pwsh",
        &["-NoProfile", "-NonInteractive", "-Command"],
        r#"
        $ErrorActionPreference = 'Stop'
        & $env:DWAVE_BIN completions powershell | Out-String | Invoke-Expression
        foreach ($line in $env:DWAVE_LINES.Split('|')) {
            $found = [System.Management.Automation.CommandCompletion]::CompleteInput(
                $line, $line.Length, $null)
            $found.CompletionMatches.CompletionText -join ' '
        }
        "#,
    );
}

#[cfg(unix)]
#[test]
fn bash_keeps_spaces_in_cache_and_config_paths() {
    let root = scratch("file-arguments");
    fs::write(root.join("work file"), "").unwrap();
    let out = command("bash", &root)
        .env("DWAVE_BIN", DWAVE)
        .args([
            "--noprofile",
            "--norc",
            "-c",
            r#"
            eval "$("$DWAVE_BIN" completions bash)"
            # Readline normally supplies this builtin's completion context.
            compopt() { :; }
            for flag in --db --config; do
                COMP_WORDS=(dwave "$flag" wor)
                COMP_CWORD=2
                _dwave dwave wor "$flag"
                [[ ${#COMPREPLY[@]} == 1 && ${COMPREPLY[0]} == 'work file' ]] || exit 1
            done
            COMP_WORDS=(dwave cache rebuild --to wor)
            COMP_CWORD=4
            _dwave dwave wor --to
            [[ ${#COMPREPLY[@]} == 1 && ${COMPREPLY[0]} == 'work file' ]] || exit 1
        "#,
        ])
        .output();
    match out {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            eprintln!("skipped: bash is not installed")
        }
        out => {
            stdout(&out.unwrap());
        }
    }
}
