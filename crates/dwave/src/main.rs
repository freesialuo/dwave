mod activity;
#[cfg(test)]
mod applicant_tests;
mod applied;
mod args;
mod awards;
mod inspect;
mod links;
mod render;
mod repo_health;
mod snapshot;
mod triage;

use anyhow::{anyhow, Context, Result};
use args::{
    AwardsCommand, CacheCommand, Cli, Command, CompletionShell, ConfigCommand, FilterArgs,
    GroupByArg, IssueCommand, IssuesArgs, PresetCommand, ProgramCommand, ReposArgs, SyncArgs,
    WatchCommand, WavesArgs,
};
use chrono::{DateTime, TimeDelta, Utc};
use clap::{CommandFactory, Parser};
use clap_complete::Shell;
use render::{CheckScope, Counted, GitHubCheck, Report, View};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    io::{self, Write},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use wave_core::{
    applications::ApplicantWave,
    config::{
        default_config_path, default_db_path, parse_duration, validate_slug, Config, ConfigFile,
    },
    drift::{wave_drift, Drift},
    engine::{
        Engine, EngineConfig, Freshness, IssueReference, ListingOptions, Refresh, RepoOptions,
        AUTO_MAX_REQUESTS,
    },
    filter::{Bound, Filter, GitHubCost, Measured, NextSync, Plan, Sort},
    gateway::{Gateway, HostPolicy},
    github::{issue_reference, GitHubClient, GitHubResult, TakenBy, BATCH_SIZE},
    rollup::{group_by_repo, sort_groups, weighted_points},
    source::HttpWaveSource,
    store::{doctor, rebuild, CacheStatus, Store},
    watch::{WatchEntry, Watcher},
};

#[derive(Debug)]
struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

fn usage(error: anyhow::Error) -> anyhow::Error {
    UsageError(format!("{error:#}")).into()
}

fn main() -> ExitCode {
    match run() {
        Ok(exit) => exit,
        Err(error) if is_broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {}", render::clean(&format!("{error:#}")));
            if error.is::<UsageError>() {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// A reader such as `head` closed stdout. JSON output wraps the I/O error.
fn is_broken_pipe(error: &anyhow::Error) -> bool {
    let kind = error
        .downcast_ref::<io::Error>()
        .map(io::Error::kind)
        .or_else(|| error.downcast_ref::<serde_json::Error>()?.io_error_kind());
    kind == Some(io::ErrorKind::BrokenPipe)
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    // Before resolving any path, so this works without a config or cache.
    if let Command::Completions { shell } = cli.command {
        io::stdout().write_all(&completions(shell))?;
        return Ok(ExitCode::SUCCESS);
    }
    let now = Utc::now();
    let config_file = ConfigFile::new(cli.config.clone().map_or_else(default_config_path, Ok)?);

    let mut report = match &cli.command {
        Command::Program(ProgramCommand::Use { slug }) => {
            validate_slug(slug).map_err(usage)?;
            config_file.update(|config| {
                config.default_program.clone_from(slug);
                Ok(())
            })?;
            Report::new(View::Fields, json!({ "default_program": slug }), Some(now)).program(slug)
        }
        Command::Config(command) => config_command(&config_file, command, now)?,
        Command::Preset(command) => preset_command(&config_file, command, now)?,
        Command::Cache(command) => cache_command(command, cli.db.as_deref(), now)?,
        Command::Awards(AwardsCommand::Diff { before, after }) => {
            awards::diff(before, after, cli.program.as_deref())?
        }
        _ => {
            let config = config_file.load()?;
            let slug = cli.program.as_deref().unwrap_or(&config.default_program);
            let program =
                if let Command::Program(ProgramCommand::Show { slug: Some(slug) }) = &cli.command {
                    slug
                } else {
                    slug
                };
            validate_slug(program).map_err(usage)?;
            let db = cli.db.clone().map_or_else(default_db_path, Ok)?;
            let mut app = App::new(
                &config,
                Store::open(db)?,
                cli.max_requests,
                cli.freshness(),
                now,
            )?;
            let mut report = app.run(&cli.command, program)?;
            if matches!(cli.command, Command::Watch(_)) && !cli.json && !cli.ndjson {
                report.load_watch_references(&app.store)?;
            }
            report.meta.metrics = app.gateway.metrics();
            report
        }
    };

    report.meta.warnings.sort();
    report.meta.warnings.dedup();
    render::write(&report, &cli)?;
    Ok(if report.changed {
        ExitCode::from(10)
    } else if report.failed_check {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// The completion script for `shell`, generated from the same definitions as
/// `--help`. It is buffered because `generate` panics on a failed write.
fn completions(shell: CompletionShell) -> Vec<u8> {
    let shell = match shell {
        CompletionShell::Bash => Shell::Bash,
        CompletionShell::PowerShell => Shell::PowerShell,
    };
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut Cli::command(), "dwave", &mut script);
    script
}

fn config_command(
    file: &ConfigFile,
    command: &ConfigCommand,
    now: DateTime<Utc>,
) -> Result<Report> {
    let (key, value) = match command {
        ConfigCommand::Get { key } => (key, file.load()?.get(key).map_err(usage)?),
        ConfigCommand::Set { key, value } => (
            key,
            file.update(|config| {
                config.set(key, value).map_err(usage)?;
                config.get(key)
            })?,
        ),
    };
    Ok(Report::new(
        View::Setting,
        json!({ "key": key, "value": value }),
        Some(now),
    ))
}

fn preset_command(
    file: &ConfigFile,
    command: &PresetCommand,
    now: DateTime<Utc>,
) -> Result<Report> {
    let (view, data) = match command {
        PresetCommand::List => (View::Presets, to_json(file.load()?.presets())?),
        PresetCommand::Save { name, filter } => {
            let filter = filter.apply(Filter::default()).map_err(usage)?;
            let preset = file.update(|config| {
                config.save_preset(name, filter).map_err(usage)?;
                config.preset(name)
            })?;
            (View::Presets, json!([preset]))
        }
        PresetCommand::Rm { name } => {
            file.update(|config| config.remove_preset(name).map_err(usage))?;
            (View::Fields, json!({ "removed_preset": name }))
        }
    };
    Ok(Report::new(view, data, Some(now)))
}

fn cache_command(
    command: &CacheCommand,
    db: Option<&std::path::Path>,
    now: DateTime<Utc>,
) -> Result<Report> {
    let path = db.map_or_else(default_db_path, |db| Ok(db.to_owned()))?;
    let report = |data| Report::new(View::Fields, data, Some(now));
    Ok(match command {
        CacheCommand::Doctor => {
            let diagnosis = doctor(&path);
            let mut result = report(to_json(&diagnosis)?);
            result.failed_check = diagnosis.status != CacheStatus::Healthy;
            result
        }
        CacheCommand::Rebuild { to } => {
            let recovery = rebuild(&path, to)?;
            let mut result = report(to_json(&recovery)?);
            result.data["destination"] = json!(to.display().to_string());
            result.meta.partial = recovery.partial;
            result.failed_check = recovery.partial;
            result
        }
        CacheCommand::Stats => report(to_json(Store::open(path)?.stats()?)?),
        CacheCommand::Prune { older_than } => report(to_json(
            Store::open(path)?.prune(cutoff(now, *older_than)?)?,
        )?),
    })
}

#[derive(Clone, Copy)]
struct ApplicantFilter {
    max: Option<u64>,
    wave: Option<ApplicantWave>,
    available: bool,
}

struct App<'a> {
    config: &'a Config,
    store: Store,
    gateway: Arc<Gateway>,
    source: HttpWaveSource,
    engine_config: EngineConfig,
    freshness: Freshness,
    now: DateTime<Utc>,
    /// The GitHub token to use, or `Some(None)` for none, instead of the
    /// one in the environment; tests never read the machine's credentials.
    github_token: Option<Option<String>>,
}

impl<'a> App<'a> {
    fn new(
        config: &'a Config,
        store: Store,
        max_requests: Option<u32>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        // Without --max-requests, a first full sync may raise the budget.
        let auto_max_requests = max_requests.is_none().then_some(AUTO_MAX_REQUESTS);
        let max_requests = max_requests.unwrap_or(config.max_requests);
        let gateway = Arc::new(Gateway::new(
            max_requests,
            HostPolicy {
                rate_per_second: config.wave_rate,
                burst: config.wave_burst,
                ..HostPolicy::default()
            },
        )?);
        let engine_config = EngineConfig {
            program_ttl: parse_duration(&config.program_ttl)?,
            waves_ttl: parse_duration(&config.waves_ttl)?,
            listing_ttl: parse_duration(&config.listing_ttl)?,
            issue_ttl: parse_duration(&config.issue_ttl)?,
            overlap: parse_duration(&config.overlap)?,
            full_interval: parse_duration(&config.full_interval)?,
            max_requests: u64::from(max_requests),
            auto_max_requests,
        };
        Ok(Self {
            config,
            store,
            source: HttpWaveSource::new(Arc::clone(&gateway)),
            gateway,
            engine_config,
            freshness,
            now,
            github_token: None,
        })
    }

    fn run(&mut self, command: &Command, program: &str) -> Result<Report> {
        match command {
            Command::Program(ProgramCommand::Show { .. }) => {
                let freshness = self.freshness;
                let refresh = self.engine().program(program, freshness)?;
                Ok(report_for(View::Fields, refresh)?.program(program))
            }
            Command::Waves(args) => self.waves(program, args),
            Command::Repo(args::RepoCommand::Inspect { repo, local }) => self.inspect(repo, *local),
            Command::Repos(args) if args.activity || args.triage => self.activity(program, args),
            Command::Repos(args) => self.repos(program, args),
            Command::Issues(args) => self.issues(program, args),
            Command::Sync(args) => self.sync(program, args),
            Command::Issue(IssueCommand::Show {
                reference,
                github,
                body,
                classify,
            }) => {
                let mut report = self.issue(program, reference, *github, *body)?;
                if *classify {
                    report.data["classification"] = wave_core::classify::classify(&report.data);
                }
                Ok(report)
            }
            Command::Issue(IssueCommand::Snapshot {
                reference,
                wave,
                user,
            }) => self.snapshot(program, reference, *wave, user.as_deref()),
            Command::Watch(command) => self.watch(program, command),
            Command::Applied(args) => self.applied(program, args),
            _ => unreachable!("local commands are handled before opening the engine"),
        }
    }

    fn engine(&mut self) -> Engine<'_, HttpWaveSource> {
        Engine::new(&mut self.store, &self.source, self.engine_config.clone())
    }

    fn github(&self) -> Result<GitHubClient> {
        let gateway = Arc::clone(&self.gateway);
        let ttl = parse_duration(&self.config.github_ttl)?;
        Ok(match &self.github_token {
            Some(token) => GitHubClient::with_token(gateway, ttl, token.clone()),
            None => GitHubClient::new(gateway, ttl),
        })
    }

    fn waves(&mut self, program: &str, args: &WavesArgs) -> Result<Report> {
        let freshness = self.freshness;
        let mut engine = self.engine();
        let resolved = engine.program(program, freshness)?;
        let id = issue_id(&resolved.data).context("program response missing its ID")?;
        let mut refresh = engine.waves(id, freshness)?;
        let now = self.now;
        if args.current {
            refresh.data.retain(|wave| active_wave(wave, now));
        } else if args.next {
            retain_next_waves(&mut refresh.data, now);
        } else if let Some(number) = args.number {
            refresh.data.retain(|wave| wave["waveNumber"] == number);
        }
        refresh.warnings.extend(resolved.warnings);
        refresh.partial |= resolved.partial;
        Ok(report_for(View::Waves { now }, refresh)?.program(program))
    }

    fn repos(&mut self, program: &str, args: &ReposArgs) -> Result<Report> {
        if args.wants_health() || args.candidates.is_some() || args.candidates_by.is_some() {
            return self.repos_with_health(program, args);
        }
        let options = RepoOptions {
            freshness: self.freshness,
            search: args.search.clone(),
            languages: args.languages.clone(),
            sort: args.sort.map(Into::into),
            limit: args.limit,
            page: args.page,
            hide_farms: args.hide_farms,
        };
        let listing = self.engine().ranked_repos(program, &options)?;
        let mut report =
            Report::new(View::Repos, Value::Array(listing.data), listing.as_of).program(program);
        let mut page = render::Page::new(args.page, args.limit, listing.total);
        page.total_exact = listing.total_exact;
        report.page = Some(page);
        report.meta.partial = listing.partial;
        report.meta.warnings = listing.warnings;
        Ok(report)
    }

    fn issues(&mut self, program: &str, args: &IssuesArgs) -> Result<Report> {
        // Without --limit every group is on page 1, so a later page is empty.
        if args.group_by.is_some() && args.limit.is_none() && args.page > 1 {
            return Err(usage(anyhow!(
                "--page with --group-by needs --limit; without it every group is on page 1"
            )));
        }
        let mut filter = self.filter(args.preset.as_deref(), &args.filter)?;
        // The bound participates in the discovery key, never the Wave query.
        filter.max_applicants = args.max_applicants;
        let available = args.github && filter.asks_for_availability();
        let verify = available || args.max_applicants.is_some();
        if args.github && args.group_by.is_some() && !verify {
            return Err(usage(anyhow!(
                "--group-by with --github needs --max-applicants or a filter for open issues nobody has taken: --no-pr or --unassigned (or a preset such as unassigned), without --has-pr, --assigned, or another --state"
            )));
        }
        let mut schedule_warnings = Vec::new();
        let mut schedule_partial = false;
        let selected = args
            .applicants_wave
            .map(|selector| {
                self.selected_wave(
                    program,
                    selector,
                    false,
                    &mut schedule_warnings,
                    &mut schedule_partial,
                )
            })
            .transpose()?;
        filter.applicants_wave = selected
            .as_ref()
            .map(|selection| selection.applicant_window(self.now))
            .transpose()?;
        // The pages of a verified listing are cut from the issues GitHub
        // leaves, so it reads the whole matching set like --all does.
        let paged_verify = verify && !args.all && args.group_by.is_none() && !args.new_since_last;
        // Rollups and --all read the whole matching set; the page applies to
        // the groups, not to the issues.
        let whole = args.all || args.group_by.is_some() || paged_verify;
        let limit = args.limit.unwrap_or(IssuesArgs::DEFAULT_LIMIT);
        let mut options = ListingOptions {
            freshness: self.freshness,
            sort: args.sort(),
            limit: if whole {
                IssuesArgs::DEFAULT_LIMIT
            } else {
                limit
            },
            page: if whole { 1 } else { args.page },
            new_since_last: args.new_since_last,
            // A new issue that GitHub is asked about leaves the queue only
            // once the answer is in.
            hold_new: verify && args.new_since_last,
            full: args.full,
            sync: false,
            all: whole,
        };
        // --exclude-applied leaves out the issues the user applied to. A
        // page is read with room for the rows it may leave out, then cut.
        let mut exclusion = if filter.exclude_applied {
            let freshness = if args.explain {
                Freshness::Offline
            } else {
                self.freshness
            };
            // A rollup reads no comments, so it rechecks none either.
            match self.exclusion(freshness, args.group_by.is_none()) {
                Ok(exclusion) => Some(exclusion),
                Err(_) if args.explain => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let lookahead = exclusion
            .as_ref()
            .filter(|_| !whole && !args.new_since_last)
            .map(|exclusion| exclusion.lookahead(&filter));
        if let Some(extra) = lookahead {
            options.limit =
                u32::try_from(u64::from(args.page) * u64::from(limit) + extra).unwrap_or(u32::MAX);
            options.page = 1;
        }
        // A paged verification stops once it has the page and one row more.
        let needed = paged_verify.then(|| {
            usize::try_from(u64::from(args.page) * u64::from(limit) + 1).unwrap_or(usize::MAX)
        });
        if args.explain {
            let github = args.github.then_some(needed.is_some());
            let mut report = self.explain(
                program,
                &filter,
                options,
                github,
                selected.map(|s| s.measured),
            )?;
            report.meta.applicants_wave = filter.applicants_wave;
            report.meta.partial |= schedule_partial;
            report.meta.warnings.extend(schedule_warnings);
            if filter.exclude_applied {
                // The listed issues' comments are read; a rollup reads none.
                let rows = match (args.group_by, args.all) {
                    (Some(_), _) => Some(0),
                    (None, true) => None,
                    (None, false) => Some(u64::from(limit)),
                };
                let recheck = exclusion
                    .as_ref()
                    .filter(|_| args.group_by.is_none())
                    .map_or(0, |exclusion| exclusion.stale());
                self.explain_applied(&mut report, rows, recheck)?;
            }
            return Ok(report);
        }
        let mut listing = match selected {
            Some(mut selection) => {
                // An incomplete schedule must not advance discovery.
                selection.resolved.partial |= schedule_partial;
                selection.resolved.warnings = schedule_warnings;
                self.engine()
                    .list_for_program(program, selection.resolved, &filter, options)?
            }
            None => self.engine().list(program, &filter, options)?,
        };
        let mut issues = std::mem::take(&mut listing.data);
        let (mut total, mut total_exact) = (listing.total, listing.total_exact);
        if let Some(exclusion) = &mut exclusion {
            let read = issues.len() as u64;
            let (kept, excluded) = exclusion.exclude(issues);
            issues = kept;
            total = total.saturating_sub(excluded.len() as u64);
            if options.hold_new {
                // Settled: an application is never a new candidate.
                let settled: Vec<_> = excluded.iter().map(String::as_str).collect();
                self.engine().acknowledge_new(&listing, &settled)?;
            }
            if lookahead.is_some() {
                // Rows past those read may hold more applications.
                total_exact &= read >= listing.total || !exclusion.unseen(&filter);
                let offset = usize::try_from(u64::from(args.page - 1) * u64::from(limit))
                    .unwrap_or(usize::MAX);
                issues = issues
                    .into_iter()
                    .skip(offset)
                    .take(limit as usize)
                    .collect();
            }
            let (warnings, partial) = exclusion.warnings();
            listing.warnings.extend(warnings);
            listing.partial |= partial;
        }
        // The rows that paging walks through, when that is not `total`.
        let mut queued = None;
        let mut check = None;
        let matching = issues.len() as u64;
        let counted = if options.hold_new && listing.total != matching {
            // Queue positions on other pages are never verified by this
            // run, even when the requested page is empty on a repeat.
            total_exact = false;
            Counted::Candidates
        } else if verify || filter.search.is_some() || filter.asks_for_availability() {
            Counted::Confirmed
        } else if !args.new_since_last
            && !whole
            && matching < u64::from(limit)
            && total > u64::from(args.page - 1) * u64::from(limit) + matching
        {
            // Only Wave can supply a total beyond a short page's last row.
            Counted::Wave
        } else {
            Counted::Unfinished
        };
        if args.github && !issues.is_empty() {
            let scope = match (verify, args.new_since_last) {
                (false, _) => CheckScope::Listed,
                (true, false) => CheckScope::Matching,
                (true, true) => CheckScope::New,
            };
            // The new issues this run holds, which nothing has settled yet.
            let held: Vec<String> = issues
                .iter()
                .filter(|_| options.hold_new)
                .filter_map(|issue| issue["id"].as_str().map(str::to_owned))
                .collect();
            let (kept, summary, waiting) = self.github_check(
                issues,
                scope,
                needed,
                (filter.applicants_wave.is_some() || args.max_applicants.is_some()).then_some(
                    ApplicantFilter {
                        max: args.max_applicants,
                        wave: filter.applicants_wave,
                        available,
                    },
                ),
                &mut listing.warnings,
            )?;
            issues = kept;
            listing.partial |= summary.unverified > 0 || summary.incomplete_wave_histories > 0;
            if verify && args.new_since_last {
                // Only now does an issue leave the queue: when it is
                // reported, taken, or not on GitHub at all. One that GitHub
                // could not check stays, and the next run finds it, as it
                // would every issue of a run that got no further than this.
                let settled: Vec<_> = held
                    .iter()
                    .filter(|id| !waiting.contains(id))
                    .map(String::as_str)
                    .collect();
                self.engine().acknowledge_new(&listing, &settled)?;
                // Only this page of the new matches was checked, so the
                // total drops by what it lost while the pages still follow
                // the whole queue of new issues: the next one is reachable
                // however many rows GitHub removed from this one.
                queued = Some(listing.total);
                total = total.saturating_sub(matching - issues.len() as u64);
                total_exact &= summary.unverified == 0;
            } else if verify {
                // Only issues GitHub confirmed are counted, and the total
                // is exact only when every candidate was checked.
                total = issues.len() as u64;
                total_exact &= summary.unverified == 0 && summary.unchecked == 0;
            }
            check = Some(summary);
        }
        if paged_verify {
            let offset =
                usize::try_from(u64::from(args.page - 1) * u64::from(limit)).unwrap_or(usize::MAX);
            issues = issues
                .into_iter()
                .skip(offset)
                .take(limit as usize)
                .collect();
        }
        if let Some(exclusion) = &mut exclusion {
            // Search lags behind new comments: read the listed issues' own.
            if args.group_by.is_none() {
                let listed = issues.len();
                issues = self.confirm_listed(exclusion, issues, &mut listing.warnings)?;
                total = total.saturating_sub((listed - issues.len()) as u64);
                // A listed issue whose comments could not be read may be an
                // application. The rows stay listed, so with
                // --new-since-last the run still reports them (exit 10);
                // partial alone never turns new rows into exit 1.
                listing.partial |= exclusion.unconfirmed() > 0;
            }
        }
        let changed = args.new_since_last && !issues.is_empty();
        let mut report = if let Some(GroupByArg::Repo) = args.group_by {
            let mut groups = group_by_repo(&issues);
            if args.sort.is_some() {
                sort_groups(&mut groups, &issues, args.sort());
            }
            let groups_total = groups.len() as u64;
            let limit = args
                .limit
                .unwrap_or_else(|| u32::try_from(groups_total).unwrap_or(u32::MAX).max(1));
            let shown: Vec<_> = groups
                .into_iter()
                .skip(
                    usize::try_from(u64::from(args.page - 1) * u64::from(limit))
                        .unwrap_or(usize::MAX),
                )
                .take(limit as usize)
                .collect();
            let view = View::RepoRollup { issues: total };
            let mut report = Report::new(view, to_json(shown)?, listing.as_of).program(program);
            report.page = Some(render::Page::new(args.page, limit, groups_total));
            report
        } else {
            let (page, limit) = if args.all {
                (1, u32::try_from(total).unwrap_or(u32::MAX).max(1))
            } else {
                (args.page, limit)
            };
            let weighted = options.sort == Sort::Weighted;
            let program_id = self.link_program_id(program)?;
            for issue in &mut issues {
                if args.classify {
                    issue["classification"] = wave_core::classify::classify(issue);
                }
                links::attach_wave_links(
                    issue,
                    program,
                    program_id
                        .as_deref()
                        .filter(|id| *id == listing.plan.remote.program_id),
                );
                if weighted {
                    issue["dwave_weighted_points"] = json!(weighted_points(issue));
                }
            }
            let mut report = Report::new(
                View::Issues { weighted },
                Value::Array(issues),
                listing.as_of,
            )
            .program(program);
            let mut paging = render::Page::new(page, limit, queued.unwrap_or(total));
            paging.total = total;
            report.page = Some(paging);
            report
        };
        if let Some(page) = &mut report.page {
            page.total_exact = total_exact;
            page.counted = counted;
        }
        report.meta.partial = listing.partial;
        report.meta.warnings = listing.warnings;
        report.meta.github_check = check;
        report.meta.applicants_wave = filter.applicants_wave;
        report.meta.applied_check = exclusion.as_ref().map(applied::Exclusion::meta);
        // A closing PR does not bump the Wave issue, so its "no PR" flag lags.
        let listed = report
            .data
            .as_array()
            .is_some_and(|issues| !issues.is_empty());
        if filter.has_pr == Some(false) && !args.github && listed {
            report.meta.warnings.push(if args.group_by.is_some() {
                "Wave PR status can lag behind GitHub, so counts may include issues that already have a PR; verify with --github before applying".into()
            } else {
                "Wave PR status can lag behind GitHub; verify with --github before applying".into()
            });
        }
        report.changed = changed;
        report.failed_check = args.new_since_last && report.meta.partial;
        Ok(report)
    }

    /// Checks `issues` against GitHub in listing order, [`BATCH_SIZE`] at a
    /// time, and records each status in the issue's `github` field.
    ///
    /// [`CheckScope::Listed`] returns every issue, with a null status where
    /// GitHub gave none. Other scopes require confirmed matches for the
    /// requested availability and/or applicant predicates.
    /// [`CheckScope::Matching`] stops early once `needed` issues are kept.
    ///
    /// Also returns the ids of the issues that were left out because they
    /// could not be checked this time: new ones go back to the discovery
    /// queue, and the caller reports the result as partial. An issue
    /// GitHub has no record of is neither: no later run could confirm it.
    fn github_check(
        &self,
        issues: Vec<Value>,
        scope: CheckScope,
        needed: Option<usize>,
        applicants: Option<ApplicantFilter>,
        warnings: &mut Vec<String>,
    ) -> Result<(Vec<Value>, GitHubCheck, Vec<String>)> {
        let client = self.github()?;
        let filtered = scope != CheckScope::Listed;
        let available = filtered && applicants.is_none_or(|a| a.available);
        let mut check = GitHubCheck {
            applicants: applicants.and_then(|a| {
                a.max.map(|max| render::ApplicantCheck {
                    max,
                    requires_available: a.available,
                    ..Default::default()
                })
            }),
            filtered,
            scope,
            issues: issues.len() as u64,
            ..GitHubCheck::default()
        };
        let mut kept = Vec::new();
        let mut waiting = Vec::new();
        let mut budget_exhausted = false;
        let mut issues = issues.into_iter().peekable();
        // Once the budget is spent or GitHub stops answering, the client
        // sends nothing more, and the remaining chunks are still read: a
        // status cached within the TTL is as good as a fetched one.
        while issues.peek().is_some() {
            if needed.is_some_and(|needed| kept.len() >= needed) {
                break;
            }
            let chunk: Vec<_> = issues.by_ref().take(BATCH_SIZE).collect();
            let references: Vec<_> = chunk.iter().map(issue_reference).collect();
            let remaining = needed.map(|n| n - kept.len());
            let wave = applicants.and_then(|a| a.wave);
            let max = applicants.and_then(|a| a.max);
            let batch = if let Some(wave) = wave {
                client.statuses_for_wave(
                    &self.store,
                    &references,
                    self.freshness,
                    self.now,
                    wave,
                    remaining.map(|n| (n, max, available)),
                )
            } else if let Some(max) = max {
                let page = remaining.map(|n| (n, max, available));
                client.statuses_for_applicants(
                    &self.store,
                    &references,
                    self.freshness,
                    self.now,
                    page,
                )
            } else {
                client.statuses_for_page(
                    &self.store,
                    &references,
                    self.freshness,
                    self.now,
                    remaining,
                )
            };
            let results = match batch {
                Ok(batch) => {
                    budget_exhausted |= batch.budget_exhausted;
                    batch.results
                }
                Err(error) => chunk.iter().map(|_| failed_enrichment(&error)).collect(),
            };
            for (mut issue, result) in chunk.into_iter().zip(results) {
                let taken = result
                    .status
                    .as_ref()
                    .filter(|_| result.verified())
                    .and_then(|status| status.taken_by);
                // A definite exclusion settles a discovery even if the other
                // predicate is unknown. Never infer zero from missing comments.
                let mut verified = result.verified();
                let mut excluded = available && taken.is_some();
                let history = result.observed().and_then(|s| s.applicant_history(wave));
                if wave.is_some()
                    && max.is_none()
                    && !result.missing
                    && !excluded
                    && history.is_none_or(|h| h.truncated)
                {
                    check.incomplete_wave_histories += 1;
                }
                if let Some(bound) = check
                    .applicants
                    .as_mut()
                    .filter(|_| !excluded && !result.missing)
                {
                    match history.and_then(|h| h.at_most(bound.max)) {
                        Some(false) => {
                            bound.over_limit += 1;
                            excluded = true;
                            verified = true;
                        }
                        Some(true) => verified = !available || verified,
                        None => {
                            bound.unknown += 1;
                            verified = false;
                        }
                    }
                }
                check.count_drift(&drift(&issue, &result).unwrap_or_default());
                attach(&mut issue, &result)?;
                warnings.extend(result.warnings);
                if result.missing {
                    check.missing += 1;
                } else if !verified {
                    check.unverified += 1;
                } else {
                    check.verified += 1;
                    if let Some(reason) = taken {
                        check.taken += 1;
                        match reason {
                            TakenBy::Closed => check.taken_by.closed += 1,
                            TakenBy::Assignee => check.taken_by.assignee += 1,
                            TakenBy::ClosingPr => check.taken_by.closing_pr += 1,
                            TakenBy::ReferencingPr => check.taken_by.referencing_pr += 1,
                        }
                    }
                }
                if !filtered || (verified && !excluded) {
                    kept.push(issue);
                } else if excluded {
                    check.removed += 1;
                } else if !verified && !result.missing {
                    waiting.extend(issue["id"].as_str().map(str::to_owned));
                }
            }
        }
        // A page can finish partway through the last chunk.
        check.unchecked = check.issues - check.verified - check.missing - check.unverified;
        if check.incomplete_wave_histories > 0 {
            warnings.push(format!(
                "Applicant history missing or incomplete for {} issue(s) in the selected wave",
                check.incomplete_wave_histories
            ));
        }
        if let Some(bound) = &check.applicants {
            if bound.unknown > 0 {
                warnings.push(format!("Applicant history missing or incomplete for {} issue(s); cannot confirm at most {} distinct visible applicants", bound.unknown, bound.max));
            }
        }
        let (of, outcome) = match scope {
            CheckScope::New => ("new", "are not listed and wait for the next run"),
            _ => ("matching", "are not listed"),
        };
        if filtered && check.missing > 0 {
            warnings.push(format!(
                "{} {of} issue(s) not found on GitHub and left out, see the other warnings",
                check.missing
            ));
        }
        if filtered && check.unverified > 0 {
            warnings.push(format!(
                "GitHub verified {} of {} {of} issues; the {} it could not check {outcome}{}",
                check.verified,
                check.issues - check.unchecked - check.missing,
                check.unverified,
                if budget_exhausted {
                    ": the request budget ran out, so rerun to continue (checked issues stay cached) or raise --max-requests"
                } else {
                    ", see the other warnings"
                }
            ));
        }
        Ok((kept, check, waiting))
    }

    fn sync(&mut self, program: &str, args: &SyncArgs) -> Result<Report> {
        let filter = self.filter(args.scope.as_deref(), &args.filter)?;
        let options = ListingOptions {
            freshness: self.freshness,
            full: args.full,
            sync: true,
            limit: 1,
            ..ListingOptions::default()
        };
        if args.explain {
            return self.explain(program, &filter, options, None, None);
        }
        let listing = self.engine().list(program, &filter, options)?;
        let mut report = Report::new(
            View::Plan {
                paged_verify: false,
            },
            json!({ "plan": listing.plan, "total": listing.total }),
            listing.as_of,
        )
        .program(program);
        report.meta.partial = listing.partial;
        report.meta.warnings = listing.warnings;
        Ok(report)
    }

    fn filter(&self, name: Option<&str>, args: &FilterArgs) -> Result<Filter> {
        let preset = name
            .map(|name| self.config.preset(name))
            .transpose()
            .map_err(usage)?;
        let requires_repo = preset.as_ref().is_some_and(|preset| preset.requires_repo);
        let filter = args
            .apply(preset.map_or_else(Filter::default, |preset| preset.filter))
            .map_err(usage)?;
        if requires_repo && filter.repos.is_empty() {
            return Err(usage(anyhow!(
                "this preset requires at least one --repo OWNER/REPO"
            )));
        }
        Ok(filter)
    }

    /// `github` is set for a `--github` run: `Some(true)` when its check may
    /// stop early, once the requested page is full.
    fn explain(
        &mut self,
        program: &str,
        filter: &Filter,
        options: ListingOptions,
        github: Option<bool>,
        schedule: Option<Measured>,
    ) -> Result<Report> {
        let (mut plan, warnings) = self.engine().explain_measured(program, filter, options)?;
        if let Some(cost) = schedule.filter(|cost| cost.requests > 0) {
            let measured = plan.measured.get_or_insert_default();
            measured.requests += cost.requests;
            measured.program |= cost.program;
            measured.schedule = cost.schedule;
        }
        if let Some(stops_early) = github {
            let cost = self.github_cost(program, filter, options, &plan, stops_early)?;
            if let Some(run) = &mut plan.next_run {
                run.github = Some(cost);
            }
        }
        let view = View::Plan {
            paged_verify: github == Some(true),
        };
        let mut report = Report::new(view, to_json(plan)?, Some(self.now)).program(program);
        report.meta.warnings = warnings;
        Ok(report)
    }

    /// What the GitHub check of the explained run would cost, judged from
    /// the cached matching issues and cached statuses alone: no request is
    /// made to Wave or to GitHub.
    fn github_cost(
        &mut self,
        program: &str,
        filter: &Filter,
        options: ListingOptions,
        plan: &Plan,
        stops_early: bool,
    ) -> Result<GitHubCost> {
        let cached = ListingOptions {
            freshness: Freshness::Offline,
            new_since_last: false,
            hold_new: false,
            full: false,
            ..options
        };
        // Offline, a cached prefix is all the run can check. Online, the
        // listing can fetch more rows, so use the scope or page bound below.
        let rows = self
            .engine()
            .list(program, filter, cached)
            .ok()
            .filter(|listing| {
                listing.as_of.is_some()
                    && (!listing.partial || self.freshness == Freshness::Offline)
            })
            .map(|listing| listing.data);
        let client = self.github()?;
        let references: Vec<_> = rows.iter().flatten().map(issue_reference).collect();
        // The run checks the listing a batch at a time, and a batch with
        // any status to fetch is one request.
        let pending_for = |batch: &[_]| {
            if let Some(wave) = filter.applicants_wave {
                client.pending_for_wave(&self.store, batch, self.freshness, self.now, wave)
            } else if filter.max_applicants.is_some() {
                client.pending_applicants(&self.store, batch, self.freshness, self.now)
            } else {
                client.pending(&self.store, batch, self.freshness, self.now)
            }
        };
        let mut pending = pending_for(&[])?;
        let mut requests = 0;
        for batch in references.chunks(BATCH_SIZE) {
            let batch = pending_for(batch)?;
            requests += batch.requests();
            pending.fetch += batch.fetch;
            pending.cached += batch.cached;
        }
        let mut cost = GitHubCost {
            requests: Some(requests),
            bound: Bound::Exact,
            issues: Some(references.len() as u64),
            cached: pending.cached,
            authenticated: pending.authenticated,
            batch_size: BATCH_SIZE as u64,
        };
        if rows.is_none() || options.new_since_last {
            // Every issue of the scope at most, and local filters only
            // narrow it; or a page of new issues, which only the run finds.
            let issues = if options.all {
                plan.estimated_issues
            } else {
                Some(u64::from(options.limit))
            };
            let fetch = if self.freshness == Freshness::Offline {
                Some(0)
            } else {
                issues
            };
            cost.issues = issues;
            cost.cached = 0;
            cost.requests = fetch.map(|fetch| {
                wave_core::github::Pending {
                    fetch,
                    cached: 0,
                    authenticated: pending.authenticated,
                }
                .requests()
            });
            cost.bound = if cost.requests.is_none() {
                Bound::Unknown
            } else {
                Bound::AtMost
            };
        } else if plan.next_sync != Some(NextSync::Cached) {
            // The sync before the check can add or drop matching issues.
            cost.bound = Bound::About;
        } else if stops_early {
            cost.bound = Bound::AtMost;
        }
        if !pending.authenticated && cost.requests.is_some_and(|requests| requests > 0) {
            // REST usually reads the issue and its timeline. A missing issue
            // or a resumed check can take fewer requests, a long timeline more.
            cost.bound = Bound::About;
        }
        Ok(cost)
    }

    // A UUID lookup is global. Only format links when the cached program
    // confirms the selected slug, without fetching it just for display.
    fn link_program_id(&mut self, program: &str) -> Result<Option<String>> {
        let cached = self.engine().program(program, Freshness::Offline)?.data;
        if cached.get("slug").is_some_and(|slug| {
            !slug
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(program))
        }) {
            return Ok(None);
        }
        Ok(cached["id"].as_str().map(str::to_owned))
    }

    fn issue(
        &mut self,
        program: &str,
        reference: &str,
        github: bool,
        body: bool,
    ) -> Result<Report> {
        let freshness = self.freshness;
        let refresh = self.resolve_issue(program, reference, freshness)?;
        let mut report = report_for(View::Issue { body }, refresh)?.program(program);
        links::attach_wave_links(
            &mut report.data,
            program,
            self.link_program_id(program)?.as_deref(),
        );
        if github {
            let client = self.github()?;
            let result = client
                .enrich_issue(&self.store, &report.data, self.freshness, self.now)
                .unwrap_or_else(|error| failed_enrichment(&error));
            attach(&mut report.data, &result)?;
            report.meta.partial |= result.partial;
            report.meta.warnings.extend(result.warnings);
        }
        Ok(report)
    }

    fn watch(&mut self, program: &str, command: &WatchCommand) -> Result<Report> {
        let now = self.now;
        let mut warnings = Vec::new();
        let mut partial = false;
        let (view, data) = match command {
            WatchCommand::Add { refs, note } => {
                let mut ids = BTreeSet::new();
                for reference in refs {
                    let refresh = self.resolve_issue(program, reference, self.freshness)?;
                    ids.insert(issue_id(&refresh.data)?.to_owned());
                    warnings.extend(refresh.warnings);
                    partial |= refresh.partial;
                }
                for id in &ids {
                    self.store.watch_add(id, note.as_deref(), now)?;
                }
                let entries = self
                    .store
                    .watchlist()?
                    .into_iter()
                    .filter(|entry: &WatchEntry| ids.contains(&entry.issue_id))
                    .collect::<Vec<_>>();
                (View::WatchList, to_json(entries)?)
            }
            WatchCommand::Rm { refs } => {
                let mut ids = BTreeSet::new();
                for reference in refs {
                    ids.insert(self.history_id(program, reference, self.freshness)?);
                }
                let mut removed = Vec::new();
                for id in ids {
                    removed
                        .push(json!({ "issue_id": id, "removed": self.store.watch_remove(&id)? }));
                }
                (View::WatchRemoved, Value::Array(removed))
            }
            WatchCommand::List { applied } => {
                let mut entries = to_json(self.store.watchlist()?)?;
                if *applied {
                    self.watch_applied(&mut entries, &mut warnings, &mut partial)?;
                }
                (View::WatchList, entries)
            }
            WatchCommand::Check { github } => {
                let client = github.then(|| self.github()).transpose()?;
                let mut watcher = Watcher::new(
                    &mut self.store,
                    &self.source,
                    now,
                    self.engine_config.issue_ttl,
                    self.freshness,
                );
                let check = watcher.check(client.as_ref())?;
                let changed = !check.changes.is_empty();
                let mut report = Report::new(View::Changes, to_json(check.changes)?, check.as_of);
                report.meta.warnings = check.warnings;
                report.meta.partial = check.partial;
                report.changed = changed;
                report.failed_check = check.partial;
                return Ok(report);
            }
            WatchCommand::Log { reference, since } => {
                let id = reference
                    .as_deref()
                    .map(|reference| self.history_id(program, reference, Freshness::Offline))
                    .transpose()?;
                (
                    View::History,
                    to_json(
                        self.store
                            .watch_log(id.as_deref(), Some(cutoff(now, *since)?))?,
                    )?,
                )
            }
        };
        let mut report = Report::new(view, data, Some(now));
        report.meta.warnings = warnings;
        report.meta.partial = partial;
        Ok(report)
    }

    fn history_id(
        &mut self,
        program: &str,
        reference: &str,
        freshness: Freshness,
    ) -> Result<String> {
        match IssueReference::parse(reference).map_err(usage)? {
            IssueReference::Id(id) => return Ok(id),
            IssueReference::GitHub(repo, number) => {
                if let Some(id) = self.store.cached_watch_reference(program, &repo, number)? {
                    return Ok(id);
                }
            }
        }
        let refresh = self.resolve_issue(program, reference, freshness)?;
        Ok(issue_id(&refresh.data)?.into())
    }

    fn resolve_issue(
        &mut self,
        program: &str,
        reference: &str,
        freshness: Freshness,
    ) -> Result<Refresh<Value>> {
        IssueReference::parse(reference).map_err(usage)?;
        let refresh = self.engine().issue(reference, freshness, program)?;
        let data = refresh
            .data
            .ok_or_else(|| missing_issue(reference, &refresh.warnings))?;
        Ok(Refresh {
            data,
            as_of: refresh.as_of,
            warnings: refresh.warnings,
            partial: refresh.partial,
        })
    }
}

/// Where what GitHub reported disagrees with the Wave record `issue`;
/// `None` when the check read nothing to compare.
fn drift(issue: &Value, result: &GitHubResult) -> Option<Vec<Drift>> {
    result.observed().map(|status| wave_drift(issue, status))
}

/// Records a GitHub check in the issue's `github` and `github_as_of` fields,
/// and where GitHub disagrees with Wave in `github_drift`.
fn attach(issue: &mut Value, result: &GitHubResult) -> Result<()> {
    let drift = drift(issue, result);
    if let Some(fields) = issue.as_object_mut() {
        fields.insert("github".into(), to_json(&result.status)?);
        fields.insert("github_as_of".into(), to_json(result.as_of)?);
        if let Some(drift) = drift {
            fields.insert("github_drift".into(), to_json(drift)?);
        }
        // Tells "GitHub has no such issue" from a check that failed.
        if result.missing {
            fields.insert("github_missing".into(), Value::Bool(true));
        }
    }
    Ok(())
}

fn failed_enrichment(error: &anyhow::Error) -> GitHubResult {
    GitHubResult {
        partial: true,
        warnings: vec![format!("GitHub enrichment failed: {error:#}")],
        ..GitHubResult::default()
    }
}

fn issue_id(value: &Value) -> Result<&str> {
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("Wave response is missing an ID"))
}

fn missing_issue(reference: &str, warnings: &[String]) -> anyhow::Error {
    let hint = warnings.join("; ");
    if hint.is_empty() {
        anyhow!("issue {reference:?} not found")
    } else {
        anyhow!("issue {reference:?} not found ({hint})")
    }
}

fn cutoff(now: DateTime<Utc>, duration: Duration) -> Result<DateTime<Utc>> {
    TimeDelta::from_std(duration)
        .ok()
        .and_then(|delta| now.checked_sub_signed(delta))
        .ok_or_else(|| usage(anyhow!("duration is outside the supported calendar")))
}

fn wave_time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

enum WaveStatus {
    Active,
    Terminal,
    Other,
}

fn wave_status(wave: &Value) -> WaveStatus {
    let status = wave["status"].as_str().unwrap_or("").to_ascii_lowercase();
    match status.as_str() {
        "active" | "current" | "ongoing" | "in_progress" | "in-progress" => WaveStatus::Active,
        "closed" | "ended" | "completed" | "cancelled" | "canceled" => WaveStatus::Terminal,
        _ => WaveStatus::Other,
    }
}

fn retain_next_waves(waves: &mut Vec<Value>, now: DateTime<Utc>) {
    let future_start = |wave: &Value| {
        let start = wave_time(&wave["startDate"])?;
        if start <= now || matches!(wave_status(wave), WaveStatus::Terminal) {
            return None;
        }
        // An open-ended wave is fine, but a supplied end must follow its start.
        if !wave["endDate"].is_null() && wave_time(&wave["endDate"])? <= start {
            return None;
        }
        Some(start)
    };
    // Compare instants, keeping all ties in the order returned by Wave.
    let earliest = waves.iter().filter_map(future_start).min();
    waves.retain(|wave| earliest.is_some() && future_start(wave) == earliest);
}

fn active_wave(wave: &Value, now: DateTime<Utc>) -> bool {
    let start = wave_time(&wave["startDate"]);
    let end = wave_time(&wave["endDate"]);
    if start.is_some_and(|start| now < start) || end.is_some_and(|end| now >= end) {
        return false;
    }
    match wave_status(wave) {
        WaveStatus::Active => true,
        WaveStatus::Terminal => false,
        WaveStatus::Other => start.is_some() && end.is_some(),
    }
}

fn report_for<T: Serialize>(view: View, refresh: Refresh<T>) -> Result<Report> {
    let mut report = Report::new(view, to_json(refresh.data)?, refresh.as_of);
    report.meta.partial = refresh.partial;
    report.meta.warnings = refresh.warnings;
    Ok(report)
}

fn to_json(value: impl Serialize) -> Result<Value> {
    Ok(serde_json::to_value(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wave_core::github::{cache_status, GhIssueStatus, GhPr};

    #[test]
    fn next_waves_compare_instants_and_keep_ties_until_the_exact_start() {
        let first = json!({
            "waveNumber": 12, "status": "upcoming",
            "startDate": "2026-12-16T14:00:00.741Z", "endDate": "2026-12-30T14:00:00Z"
        });
        let tied = json!({"waveNumber": 14, "startDate": "2026-12-16T06:00:00.741-08:00"});
        let later = json!({"waveNumber": 13, "startDate": "2026-12-16T05:01:00-09:00"});
        let schedule = vec![later.clone(), tied.clone(), first.clone()];
        let before = "2026-12-16T14:00:00.740Z".parse().unwrap();
        let at_start = "2026-12-16T14:00:00.741Z".parse().unwrap();
        let mut waves = schedule.clone();
        retain_next_waves(&mut waves, before);
        assert_eq!(waves, [tied, first.clone()]);
        assert!(!active_wave(&first, before));

        let mut waves = schedule;
        retain_next_waves(&mut waves, at_start);
        assert_eq!(waves, [later]);
        assert!(active_wave(&first, at_start));
        let end = "2026-12-30T14:00:00Z".parse().unwrap();
        assert!(!active_wave(&first, end));
        retain_next_waves(&mut waves, end);
        assert!(waves.is_empty());
    }

    #[test]
    fn next_waves_skip_terminal_and_invalid_schedules_even_at_the_same_start() {
        let start = "2026-12-16T14:00:00Z";
        let valid = json!({"startDate": start, "endDate": null});
        let mut waves = vec![
            json!({"status": "upcoming"}),
            json!({"startDate": "soon"}),
            json!({"startDate": start, "status": "CANCELLED"}),
            json!({"startDate": start, "status": "completed"}),
            json!({"startDate": start, "endDate": "unknown"}),
            json!({"startDate": start, "endDate": start}),
            json!({"startDate": start, "endDate": "2026-12-16T13:59:00Z"}),
            valid.clone(),
        ];
        retain_next_waves(&mut waves, "2026-12-11T14:00:00Z".parse().unwrap());
        assert_eq!(waves, [valid]);
    }

    /// The check never reads the machine's GitHub credentials in tests:
    /// each one runs with a made-up token and with none.
    const TOKENS: [Option<&str>; 2] = [Some("fixture-token"), None];

    /// An app whose request budget is spent, so that it cannot reach the
    /// network whatever it tries.
    fn app_without_budget<'a>(config: &'a Config, token: Option<&str>) -> App<'a> {
        let mut app = App::new(
            config,
            Store::memory().unwrap(),
            Some(0),
            Freshness::Default,
            Utc::now(),
        )
        .unwrap();
        app.github_token = Some(token.map(str::to_owned));
        app
    }

    fn rows(numbers: std::ops::RangeInclusive<u64>) -> Vec<Value> {
        numbers
            .map(|number| {
                json!({
                    "id": format!("issue-{number}"), "gitHubIssueNumber": number,
                    "repo": { "gitHubRepoFullName": "o/r" },
                })
            })
            .collect()
    }

    #[test]
    fn a_cached_page_with_lookahead_needs_no_further_github_checks() {
        let config = Config::default();
        for freshness in [Freshness::Offline, Freshness::Default] {
            for token in TOKENS {
                let mut app = app_without_budget(&config, token);
                app.freshness = freshness;
                let free = GhIssueStatus::new("o/r", "open", [], []);
                let taken = GhIssueStatus::new("o/r", "closed", [], []);
                for (number, status) in [(1, &free), (2, &taken), (3, &free), (4, &free)] {
                    cache_status(&app.store, "o/r", number, Some(status), app.now).unwrap();
                }

                // One result and a lookahead are enough. The fourth cached
                // answer is free, but #5 would require another request.
                let mut warnings = Vec::new();
                let (kept, check, waiting) = app
                    .github_check(
                        rows(1..=128),
                        CheckScope::Matching,
                        Some(2),
                        None,
                        &mut warnings,
                    )
                    .unwrap();
                assert_eq!(kept.len(), 3);
                assert_eq!((check.verified, check.taken), (4, 1));
                assert_eq!((check.unverified, check.unchecked), (0, 124));
                assert!(warnings.is_empty() && waiting.is_empty(), "{warnings:?}");
            }
        }
    }

    #[test]
    fn a_gap_before_github_lookahead_still_makes_the_page_partial() {
        let config = Config::default();
        let mut app = app_without_budget(&config, None);
        app.freshness = Freshness::Offline;
        let free = GhIssueStatus::new("o/r", "open", [], []);
        for number in [1, 3, 5] {
            cache_status(&app.store, "o/r", number, Some(&free), app.now).unwrap();
        }
        let mut warnings = Vec::new();
        let (kept, check, waiting) = app
            .github_check(
                rows(1..=5),
                CheckScope::Matching,
                Some(2),
                None,
                &mut warnings,
            )
            .unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1]["id"], "issue-3");
        assert_eq!((check.unverified, check.unchecked), (1, 2));
        assert_eq!(waiting, ["issue-2"]);
        assert!(!warnings.is_empty());
    }

    /// Runs the check over 130 issues with a spent request budget. Only
    /// o/r#1 (free), #2 (taken) and #120 (free) have a cached status.
    fn check_without_budget(
        scope: CheckScope,
        token: Option<&str>,
    ) -> (Vec<Value>, GitHubCheck, Vec<String>) {
        let config = Config::default();
        let app = app_without_budget(&config, token);
        let free = GhIssueStatus::new("o/r", "open", [], []);
        let pull = GhPr::new("https://github.com/o/r/pull/9", "open", false, Some(true));
        let taken = GhIssueStatus::new("o/r", "open", [], [pull]);
        for (number, status) in [(1, &free), (2, &taken), (120, &free)] {
            cache_status(&app.store, "o/r", number, Some(status), app.now).unwrap();
        }
        let mut warnings = Vec::new();
        let (kept, check, waiting) = app
            .github_check(rows(1..=130), scope, None, None, &mut warnings)
            .unwrap();
        assert_eq!(app.gateway.metrics().requests, 0);
        assert_eq!(
            check.issues,
            check.verified + check.missing + check.unverified + check.unchecked
        );
        // Exactly the issues that were left out unchecked wait for a retry.
        let dropped = if check.filtered { check.unverified } else { 0 };
        assert_eq!(waiting.len() as u64, dropped);
        assert!(waiting
            .iter()
            .all(|id| kept.iter().all(|issue| issue["id"] != id.as_str())));
        // As the report does: repeats of one warning collapse.
        warnings.sort();
        warnings.dedup();
        (kept, check, warnings)
    }

    const BUDGET: &str = "request budget reached before GitHub checked every issue; rerun to continue (checked issues stay cached), or raise --max-requests";

    /// The warnings of a check that ran out of budget, before its summary.
    fn budget_warnings(token: Option<&str>) -> Vec<&'static str> {
        match token {
            Some(_) => vec![BUDGET],
            None => vec![
                "GitHub is unauthenticated (60 requests/hour)",
                "without a GitHub token a check typically takes 2 requests per issue; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to check 100 issues per request (about 100 times cheaper)",
                BUDGET,
            ],
        }
    }

    #[test]
    fn a_spent_budget_leaves_unchecked_issues_out_of_a_verified_listing() {
        for token in TOKENS {
            let (kept, check, warnings) = check_without_budget(CheckScope::Matching, token);
            // Only the issues GitHub confirmed as free are listed. #120 sits
            // past the batch that ran out of budget, and its cached answer
            // still counts.
            let ids: Vec<_> = kept.iter().map(|issue| &issue["id"]).collect();
            assert_eq!(ids, ["issue-1", "issue-120"]);
            assert_eq!(kept[0]["github"]["available"], true);
            assert_eq!(kept[1]["github"]["available"], true);
            assert_eq!(
                serde_json::to_value(&check).unwrap(),
                json!({
                    "filtered": true, "scope": "matching", "issues": 130, "verified": 3, "taken": 1,
                    "taken_by": { "closed": 0, "assignee": 0, "closing_pr": 1, "referencing_pr": 0 },
                    "removed": 1, "missing": 0, "unverified": 127, "unchecked": 0,
                    "drift": 0,
                    "drift_by": { "assignee": 0, "pr": 0, "closed": 0, "applications": 0 },
                })
            );
            let mut expected = budget_warnings(token);
            expected.push("GitHub verified 3 of 130 matching issues; the 127 it could not check are not listed: the request budget ran out, so rerun to continue (checked issues stay cached) or raise --max-requests");
            expected.sort_unstable();
            assert_eq!(warnings, expected, "{token:?}");
        }
    }

    #[test]
    fn a_spent_budget_leaves_new_issues_waiting_and_annotated_ones_without_a_verdict() {
        for token in TOKENS {
            let (kept, check, warnings) = check_without_budget(CheckScope::New, token);
            // Only confirmed new issues are reported. The taken one is
            // dropped for good; the unchecked ones wait for the next run.
            let ids: Vec<_> = kept.iter().map(|issue| &issue["id"]).collect();
            assert_eq!(ids, ["issue-1", "issue-120"]);
            assert_eq!(
                (
                    check.verified,
                    check.removed,
                    check.unverified,
                    check.unchecked
                ),
                (3, 1, 127, 0)
            );
            let mut expected = budget_warnings(token);
            expected.push("GitHub verified 3 of 130 new issues; the 127 it could not check are not listed and wait for the next run: the request budget ran out, so rerun to continue (checked issues stay cached) or raise --max-requests");
            expected.sort_unstable();
            assert_eq!(warnings, expected, "{token:?}");

            let (kept, check, warnings) = check_without_budget(CheckScope::Listed, token);
            assert_eq!(kept.len(), 130);
            assert_eq!(kept[1]["github"]["taken_by"], "closing_pr");
            assert_eq!(kept[119]["github"]["available"], true);
            let unchecked = kept.iter().filter(|issue| issue["github"].is_null());
            assert_eq!(unchecked.count(), 127);
            assert!(kept[2]["github_as_of"].is_null());
            assert_eq!(
                (check.filtered, check.verified, check.taken, check.removed),
                (false, 3, 1, 0)
            );
            assert_eq!((check.unverified, check.unchecked), (127, 0));
            let mut expected = budget_warnings(token);
            expected.sort_unstable();
            assert_eq!(warnings, expected, "{token:?}");
        }
    }

    #[test]
    fn an_issue_github_could_not_settle_is_never_shown_as_available() {
        // What a check without a token finds when an open pull request in
        // another repository cross-references the issue: it may close it.
        let outside = GhPr::new("https://github.com/else/where/pull/7", "open", false, None);
        let unsettled = GhIssueStatus::new("o/r", "open", [], [outside]);
        let free = GhIssueStatus::new("o/r", "open", [], []);
        let doubt = "GitHub does not say without a token whether open PR else/where#7 closes o/r#1; set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login`, to find out";
        for token in TOKENS {
            let config = Config::default();
            let app = app_without_budget(&config, token);
            cache_status(&app.store, "o/r", 1, Some(&unsettled), app.now).unwrap();
            cache_status(&app.store, "o/r", 2, Some(&free), app.now).unwrap();
            let check = |scope| {
                let mut warnings = Vec::new();
                let (kept, check, waiting) = app
                    .github_check(rows(1..=2), scope, None, None, &mut warnings)
                    .unwrap();
                (kept, check, waiting, warnings)
            };

            // Asked for free issues, the listing leaves it out, as one it
            // could not check: neither taken nor available. A new one
            // waits for the next run.
            for (scope, outcome) in [
                (
                    CheckScope::Matching,
                    "matching issues; the 1 it could not check are not listed",
                ),
                (
                    CheckScope::New,
                    "new issues; the 1 it could not check are not listed and wait for the next run",
                ),
            ] {
                let (kept, summary, waiting, warnings) = check(scope);
                assert_eq!(kept.len(), 1, "{scope:?}");
                assert_eq!(kept[0]["id"], "issue-2");
                assert_eq!(waiting, ["issue-1"]);
                assert_eq!(
                    (
                        summary.verified,
                        summary.taken,
                        summary.removed,
                        summary.unverified
                    ),
                    (1, 0, 0, 1)
                );
                assert_eq!(
                    warnings,
                    [
                        doubt.to_owned(),
                        format!("GitHub verified 1 of 2 {outcome}, see the other warnings"),
                    ]
                );
            }

            // Where the row stays, it carries the facts and no verdict.
            let (kept, summary, waiting, warnings) = check(CheckScope::Listed);
            assert_eq!(kept.len(), 2);
            assert!(waiting.is_empty());
            assert_eq!((summary.verified, summary.unverified), (1, 1));
            let github = &kept[0]["github"];
            assert_eq!(github["available"], Value::Null);
            assert_eq!(github["taken_by"], Value::Null);
            assert_eq!(github["prs"][0]["closes"], Value::Null);
            assert_eq!(kept[1]["github"]["available"], true);
            assert_eq!(warnings, [doubt]);
            assert_eq!(app.gateway.metrics().requests, 0);
        }
    }

    #[test]
    fn a_stopped_refresh_is_reported_once_when_the_cache_answers_every_issue() {
        let free = GhIssueStatus::new("o/r", "open", [], []);
        for token in TOKENS {
            let config = Config::default();
            // Every issue is cached, a fresh answer is asked for, and no
            // request can be made.
            let mut app = app_without_budget(&config, token);
            app.freshness = Freshness::Fresh;
            let cached_at = app.now - chrono::TimeDelta::minutes(5);
            for number in 1..=3 {
                cache_status(&app.store, "o/r", number, Some(&free), cached_at).unwrap();
            }
            let mut warnings = Vec::new();
            let (kept, check, waiting) = app
                .github_check(rows(1..=3), CheckScope::Matching, None, None, &mut warnings)
                .unwrap();
            // The cached statuses answer, dated as they are.
            assert_eq!((check.verified, check.unverified), (3, 0));
            assert!(waiting.is_empty());
            assert!(kept
                .iter()
                .all(|issue| issue["github_as_of"] == to_json(cached_at).unwrap()));
            // And the report says once that the check stopped, and why.
            warnings.sort();
            warnings.dedup();
            let count = |text: &str| warnings.iter().filter(|warning| *warning == text).count();
            assert_eq!(count(BUDGET), 1, "{warnings:?}");
            assert_eq!(
                count("the GitHub check stopped before it refreshed every issue; statuses cached within the TTL answer for the rest (see github_as_of)"),
                1,
                "{warnings:?}"
            );
        }
    }

    #[test]
    fn issues_github_has_no_record_of_are_not_waited_for() {
        let free = GhIssueStatus::new("o/r", "open", [], []);
        for token in TOKENS {
            let config = Config::default();
            let app = app_without_budget(&config, token);
            // #1 is free, GitHub has no #2, nobody could ask about #3, and
            // the last Wave record names no GitHub issue at all.
            cache_status(&app.store, "o/r", 1, Some(&free), app.now).unwrap();
            cache_status(&app.store, "o/r", 2, None, app.now).unwrap();
            let issues = || {
                let mut issues = rows(1..=3);
                issues.push(json!({ "id": "unlinked" }));
                issues
            };
            for scope in [CheckScope::Matching, CheckScope::New] {
                let mut warnings = Vec::new();
                let (kept, check, waiting) = app
                    .github_check(issues(), scope, None, None, &mut warnings)
                    .unwrap();
                let ids: Vec<_> = kept.iter().map(|issue| &issue["id"]).collect();
                assert_eq!(ids, ["issue-1"], "{scope:?}");
                // Only the issue a later run could confirm waits for one.
                assert_eq!(waiting, ["issue-3"]);
                assert_eq!(
                    (
                        check.issues,
                        check.verified,
                        check.missing,
                        check.unverified
                    ),
                    (4, 1, 2, 1)
                );
                assert_eq!((check.taken, check.removed, check.unchecked), (0, 0, 0));
                assert!(warnings.contains(&"GitHub issue o/r#2 is unavailable".to_owned()));
                assert!(warnings
                    .contains(&"Wave issue has no GitHub repository or issue number".to_owned()));
                let of = if scope == CheckScope::New {
                    "new"
                } else {
                    "matching"
                };
                assert!(warnings.contains(&format!(
                    "2 {of} issue(s) not found on GitHub and left out, see the other warnings"
                )));
                let summary = warnings.last().unwrap();
                assert!(
                    summary.starts_with(&format!(
                        "GitHub verified 1 of 2 {of} issues; the 1 it could not check "
                    )),
                    "{summary}"
                );
            }
            // Without anything left to wait for, there is nothing to warn
            // of beyond the answers themselves.
            let mut warnings = Vec::new();
            let gone = vec![rows(2..=2).remove(0), json!({ "id": "unlinked" })];
            let (kept, check, waiting) = app
                .github_check(gone, CheckScope::New, None, None, &mut warnings)
                .unwrap();
            assert!(kept.is_empty() && waiting.is_empty());
            assert_eq!((check.missing, check.unverified), (2, 0));
            assert_eq!(
                warnings,
                [
                    "GitHub issue o/r#2 is unavailable",
                    "Wave issue has no GitHub repository or issue number",
                    "2 new issue(s) not found on GitHub and left out, see the other warnings",
                ]
            );

            // An annotated listing keeps the rows and marks them.
            let mut warnings = Vec::new();
            let (kept, check, waiting) = app
                .github_check(issues(), CheckScope::Listed, None, None, &mut warnings)
                .unwrap();
            assert!(waiting.is_empty());
            assert_eq!((check.missing, check.unverified), (2, 1));
            let marked: Vec<_> = kept
                .iter()
                .map(|issue| {
                    (
                        issue["github"].is_null(),
                        issue.get("github_missing").cloned(),
                    )
                })
                .collect();
            assert_eq!(
                marked,
                [
                    (false, None),
                    (true, Some(json!(true))),
                    (true, None),
                    (true, Some(json!(true))),
                ]
            );
            assert_eq!(app.gateway.metrics().requests, 0);
        }
    }

    /// Answers GitHub requests from a script: GETs by URL prefix, and
    /// GraphQL queries in order. Anything else panics.
    pub(super) struct FakeGitHub {
        gets: std::sync::Mutex<Vec<(&'static str, Value)>>,
        graphql: std::sync::Mutex<Vec<Value>>,
    }

    impl FakeGitHub {
        pub(super) fn new(gets: Vec<(&'static str, Value)>, graphql: Vec<Value>) -> Self {
            Self {
                gets: std::sync::Mutex::new(gets),
                graphql: std::sync::Mutex::new(graphql),
            }
        }

        fn reply(body: &Value) -> wave_core::gateway::HttpResponse {
            wave_core::gateway::HttpResponse {
                status: 200,
                headers: Default::default(),
                body: serde_json::to_vec(body).unwrap(),
            }
        }
    }

    impl wave_core::gateway::HttpTransport for FakeGitHub {
        fn get(
            &self,
            _: &wave_core::gateway::GetRequest,
            url: &reqwest::Url,
            _: Duration,
        ) -> std::result::Result<wave_core::gateway::HttpResponse, wave_core::gateway::TransportError>
        {
            let mut gets = self.gets.lock().unwrap();
            let index = gets
                .iter()
                .position(|(prefix, _)| url.as_str().starts_with(prefix))
                .unwrap_or_else(|| panic!("unexpected GET {url}"));
            Ok(Self::reply(&gets.remove(index).1))
        }

        fn post_graphql(
            &self,
            _: &wave_core::gateway::GraphQlRequest,
            _: &reqwest::Url,
            _: Duration,
        ) -> std::result::Result<wave_core::gateway::HttpResponse, wave_core::gateway::TransportError>
        {
            let mut queries = self.graphql.lock().unwrap();
            assert!(!queries.is_empty(), "unexpected GraphQL query");
            Ok(Self::reply(&queries.remove(0)))
        }
    }

    const APPLICANT: &str = "fixture-user";

    /// An app with a cached login and search listing o/r#1 and o/r#2. The
    /// comments of #1 were read two hours ago and of #2 just now; neither
    /// read found an application.
    fn stale_exclusion_app(
        config: &Config,
        freshness: Freshness,
        transport: Option<FakeGitHub>,
    ) -> App<'_> {
        use wave_core::applied::{cache_applications, cache_comment_check, cache_login};
        let mut app = app_without_budget(config, Some("fixture-token"));
        app.freshness = freshness;
        if let Some(transport) = transport {
            app.gateway =
                Arc::new(Gateway::with_transport(5, HostPolicy::default(), transport).unwrap());
        }
        let now = app.now;
        cache_login(&app.store, APPLICANT, Some("fixture-token"), now).unwrap();
        let application = |number: u64| wave_core::applied::Application {
            repo: "o/r".into(),
            number,
            title: String::new(),
            state: "open".into(),
            assignees: Vec::new(),
            url: None,
            updated_at: None,
            applied_at: None,
        };
        cache_applications(
            &app.store,
            APPLICANT,
            &[application(1), application(2)],
            now,
        )
        .unwrap();
        let old = now - chrono::TimeDelta::hours(2);
        cache_comment_check(&app.store, APPLICANT, "o/r", 1, None, old).unwrap();
        cache_comment_check(&app.store, APPLICANT, "o/r", 2, None, now).unwrap();
        app
    }

    /// The numbers the exclusion leaves out of o/r#1..=2, its counters, and
    /// its warnings.
    fn excluded_numbers(
        app: &App,
        freshness: Freshness,
        recheck: bool,
    ) -> (Vec<String>, Value, Vec<String>) {
        let mut exclusion = app.exclusion(freshness, recheck).unwrap();
        let (_, ids) = exclusion.exclude(rows(1..=2));
        let (warnings, _) = exclusion.warnings();
        (ids, exclusion.meta(), warnings)
    }

    fn graphql_comments(first: &[(u64, bool)]) -> Value {
        let phrase = format!("@{APPLICANT} has applied to work on this issue");
        let mut repo = serde_json::Map::new();
        for (number, applied) in first {
            let nodes = if *applied {
                json!([{"author": {"__typename": "User", "login": APPLICANT}, "body": phrase, "createdAt": "2026-12-16T00:00:00Z"}])
            } else {
                json!([{"author": {"__typename": "User", "login": APPLICANT}, "body": "a question"}])
            };
            repo.insert(
                format!("i{number}"),
                json!({"comments": {"pageInfo": {"hasNextPage": false}, "nodes": nodes}}),
            );
        }
        json!({"data": {"r0": repo}})
    }

    #[test]
    fn an_old_read_without_an_application_counts_the_search_hit_unless_read_again() {
        let config = Config::default();
        // A rollup reads no comments: the old read's hit counts as applied,
        // the recent read's does not.
        let app = stale_exclusion_app(&config, Freshness::Default, None);
        let (ids, meta, warnings) = excluded_numbers(&app, Freshness::Default, false);
        assert_eq!(ids, ["issue-1"]);
        assert_eq!(
            (&meta["rechecked"], &meta["assumed_applied"]),
            (&json!(0), &json!(1))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("--group-by reads no comments")),
            "{warnings:?}"
        );
        // A listing reads it again, but the budget is spent.
        let (ids, meta, warnings) = excluded_numbers(&app, Freshness::Default, true);
        assert_eq!(ids, ["issue-1"]);
        assert_eq!(meta["assumed_applied"], 1);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("could not be read again")),
            "{warnings:?}"
        );
        assert_eq!(app.gateway.metrics().requests, 0);

        // With budget, one GraphQL query reads #1 again: still no application.
        let fake = FakeGitHub::new(vec![], vec![graphql_comments(&[(1, false)])]);
        let app = stale_exclusion_app(&config, Freshness::Default, Some(fake));
        let (ids, meta, warnings) = excluded_numbers(&app, Freshness::Default, true);
        assert!(ids.is_empty(), "{ids:?}");
        assert_eq!(
            (&meta["rechecked"], &meta["assumed_applied"]),
            (&json!(1), &json!(0))
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(app.gateway.metrics().requests, 1);
        // The new read is cached: the next run trusts it without a request.
        let (ids, meta, _) = excluded_numbers(&app, Freshness::Default, true);
        assert!(ids.is_empty());
        assert_eq!(meta["rechecked"], 0);
        assert_eq!(app.gateway.metrics().requests, 1);
    }

    #[test]
    fn fresh_reads_every_check_that_found_no_application_again() {
        let config = Config::default();
        let items: Vec<Value> = [1, 2]
            .iter()
            .map(|number| {
                json!({
                    "repository_url": "https://api.github.com/repos/o/r", "number": number,
                    "title": "t", "state": "open", "assignees": [],
                })
            })
            .collect();
        let search = json!({ "items": items });
        // The user applied to #2 since its recent read.
        let fake = FakeGitHub::new(
            vec![
                ("https://api.github.com/user", json!({"login": APPLICANT})),
                ("https://api.github.com/search/issues", search),
            ],
            vec![graphql_comments(&[(1, false), (2, true)])],
        );
        let app = stale_exclusion_app(&config, Freshness::Fresh, Some(fake));
        let mut exclusion = app.exclusion(Freshness::Fresh, true).unwrap();
        let (kept, ids) = exclusion.exclude(rows(1..=2));
        assert_eq!(ids, ["issue-2"]);
        let meta = exclusion.meta();
        assert_eq!(
            (&meta["rechecked"], &meta["assumed_applied"]),
            (&json!(2), &json!(0))
        );
        assert_eq!(app.gateway.metrics().requests, 3);
        // The listed #1 was just read again: it is not read a second time.
        let mut warnings = Vec::new();
        let kept = app
            .confirm_listed(&mut exclusion, kept, &mut warnings)
            .unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(app.gateway.metrics().requests, 3);
        // A --fresh rollup reads nothing again: both hits count as applied.
        let app = stale_exclusion_app(&config, Freshness::Fresh, None);
        let (ids, meta, _) = excluded_numbers(&app, Freshness::Fresh, false);
        assert_eq!(ids, ["issue-1", "issue-2"]);
        assert_eq!(meta["assumed_applied"], 2);
    }

    /// `dwave applied` with the GitHub side cached: o/r#1 and o/r#2 (both
    /// on Wave) and gone/repo#3 (a repository outside the program). Wave
    /// answers through `transport`, within `budget` requests.
    fn applied_through_wave(config: &Config, budget: u32, transport: FakeGitHub) -> (Report, u32) {
        use wave_core::applied::{cache_applications, cache_comment_check, cache_login};
        let mut app = app_without_budget(config, Some("fixture-token"));
        app.gateway =
            Arc::new(Gateway::with_transport(budget, HostPolicy::default(), transport).unwrap());
        app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
        app.engine_config.max_requests = u64::from(budget);
        let now = app.now;
        cache_login(&app.store, APPLICANT, Some("fixture-token"), now).unwrap();
        let application = |repo: &str, number: u64| wave_core::applied::Application {
            repo: repo.into(),
            number,
            title: format!("Issue {number}"),
            state: "open".into(),
            assignees: Vec::new(),
            url: None,
            updated_at: None,
            applied_at: None,
        };
        let apps = [
            application("o/r", 1),
            application("o/r", 2),
            application("gone/repo", 3),
        ];
        cache_applications(&app.store, APPLICANT, &apps, now).unwrap();
        for app_row in &apps {
            cache_comment_check(
                &app.store,
                APPLICANT,
                &app_row.repo,
                app_row.number,
                Some(now),
                now,
            )
            .unwrap();
        }
        let args = args::AppliedArgs {
            changes: false,
            github: false,
            reconcile: false,
            summary: false,
            timeline: false,
            user: None,
            since: None,
            wave: None,
        };
        let report = app.applied("stellar", &args).unwrap();
        (report, app.gateway.metrics().requests)
    }

    /// The Wave record of o/r#`number`.
    pub(super) fn wave_issue(number: u64) -> Value {
        json!({
            "id": format!("wave-{number}"), "state": "open", "points": 50 * number,
            "title": format!("Issue {number}"),
            "waveProgramId": "program-id", "gitHubIssueNumber": number,
            "repo": {"id": "r-id", "gitHubRepoFullName": "o/r"},
        })
    }

    pub(super) const WAVE_PROGRAM: &str =
        "https://wave-api.drips.network/api/wave-programs/stellar";
    const WAVE_REPOS: &str = "https://wave-api.drips.network/api/wave-programs/program-id/repos";
    pub(super) const WAVE_ISSUES: &str =
        "https://wave-api.drips.network/api/issues?waveProgramId=program-id";

    pub(super) fn wave_page(data: Vec<Value>) -> Value {
        let total = data.len();
        json!({"data": data, "pagination": {"hasNextPage": false, "nextCursor": null, "total": total}})
    }

    fn no_repos() -> Value {
        json!({"data": [], "pagination": {"hasNextPage": false, "total": 0}})
    }

    /// Wave's answers when the repository search finds o/r but not
    /// gone/repo, whose issue #3 is then looked up by its GitHub title and
    /// in the program's only page of issues.
    fn wave_answers() -> Vec<(&'static str, Value)> {
        vec![
            (WAVE_PROGRAM, json!({"id": "program-id", "slug": "stellar"})),
            (
                WAVE_REPOS,
                json!({"data": [{"id": "record", "repo": {"id": "r-id", "gitHubRepoFullName": "o/r"}}],
                       "pagination": {"hasNextPage": false, "total": 1}}),
            ),
            (WAVE_ISSUES, wave_page(vec![wave_issue(2), wave_issue(1)])),
            (WAVE_REPOS, no_repos()),
            (
                "https://api.github.com/repos/gone/repo/issues/3",
                json!({"number": 3, "title": "Gone issue"}),
            ),
            // The search by title, then the program's issues.
            (WAVE_ISSUES, wave_page(Vec::new())),
            (WAVE_ISSUES, wave_page(vec![wave_issue(2), wave_issue(1)])),
        ]
    }

    // A cold review with 28 applications and enough budget for four Wave records.
    fn budgeted_board(config: &Config) -> App<'_> {
        let mut app = app_without_budget(config, Some("fixture-token"));
        app.now = "2026-12-17T00:00:00Z".parse().unwrap();
        let old = app.now - TimeDelta::days(2);
        let mut items = Vec::new();
        let mut comments = Vec::new();
        for number in 1..=28 {
            let mut issue = wave_issue(number);
            issue["points"] = json!(25);
            app.store.upsert_issue(&issue, old).unwrap();
            items.push(json!({
                "repository_url": "https://api.github.com/repos/o/r", "number": number,
                "title": "t", "state": "open", "assignees": [],
            }));
            comments.push((number, true));
        }
        // Five calls for the program, schedule, viewer, search and a single
        // comment batch. The cached repo ID leaves three pages for all 28.
        let mut gets = vec![
            (WAVE_PROGRAM, json!({"id": "program-id", "slug": "stellar"})),
            (
                "https://wave-api.drips.network/api/wave-programs/program-id/waves",
                wave_page(vec![
                    json!({"id":"wave-12", "waveNumber":12, "status":"active",
                 "startDate":"2026-12-10T00:00:00Z", "endDate":"2026-12-30T00:00:00Z"}),
                ]),
            ),
            ("https://api.github.com/user", json!({"login": APPLICANT})),
            (
                "https://api.github.com/search/issues",
                json!({"items":items}),
            ),
        ];
        for (cursor, numbers) in [("a", 1..=2), ("b", 3..=3), ("c", 4..=4)] {
            let issues: Vec<_> = numbers.map(wave_issue).collect();
            gets.push((
                WAVE_ISSUES,
                json!({"data":issues, "pagination":{
                    "hasNextPage":true, "nextCursor":cursor, "total":28
                }}),
            ));
        }
        let fake = FakeGitHub::new(gets, vec![graphql_comments(&comments)]);
        app.gateway = Arc::new(Gateway::with_transport(8, HostPolicy::default(), fake).unwrap());
        app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
        app.engine_config.max_requests = 8;
        app.freshness = Freshness::Fresh;
        app
    }

    #[test]
    fn summary_uses_the_same_requests_and_partial_evidence_as_reconciliation() {
        let config = Config::default();
        let run = |summary: bool| {
            let mut app = budgeted_board(&config);
            let args = args::AppliedArgs {
                changes: false,
                github: false,
                reconcile: !summary,
                summary,
                timeline: false,
                user: None,
                since: None,
                wave: Some(args::WaveSelector::Current),
            };
            let report = app.applied("stellar", &args).unwrap();
            assert_eq!(app.gateway.metrics().requests, 8);
            assert!(report.meta.partial);
            report
        };
        let full = run(false);
        let compact = run(true);
        assert_eq!(full.meta.warnings, compact.meta.warnings);
        assert_eq!(compact.data[0]["applications"], 28);
        assert_eq!(
            compact.data[0]["points"],
            full.meta.applications.unwrap()["points"]
        );
        assert_eq!(compact.meta.applications.unwrap()["wave_number"], 12);
    }

    #[test]
    fn fresh_applied_shares_program_and_repository_reads_within_eight_requests() {
        let config = Config::default();
        let mut app = budgeted_board(&config);
        let old = app.now - TimeDelta::days(2);
        let args = args::AppliedArgs {
            changes: false,
            github: false,
            reconcile: false,
            summary: false,
            timeline: false,
            user: None,
            since: None,
            wave: Some(args::WaveSelector::Current),
        };
        let report = app.applied("stellar", &args).unwrap();
        assert_eq!(app.gateway.metrics().requests, 8);
        assert!(report.meta.partial);
        let summary = report.meta.applications.as_ref().unwrap();
        assert_eq!(summary["wave_lookup"]["fetched"], 4);
        assert_eq!(summary["wave_lookup"]["cached"], 24);
        assert_eq!(summary["slots"]["remaining"], Value::Null);
        let rows = report.data.as_array().unwrap();
        assert_eq!(rows.len(), 28);
        assert_eq!(rows[3]["points"], 200);
        assert_eq!(rows[3]["wave_refresh_fallback"], Value::Null);
        for row in &rows[4..] {
            assert_eq!(row["wave_lookup"], "cached");
            assert_eq!(row["wave_refresh_fallback"], "skipped_budget");
            assert_eq!(row["wave_fetched_at"], json!(old));
            assert_eq!(row["points"], 25);
        }
        app.freshness = Freshness::Offline;
        let replay = app.applied("stellar", &args).unwrap();
        assert_eq!(app.gateway.metrics().requests, 8);
        assert_eq!(replay.data[4]["wave_fetched_at"], json!(old));
        assert_eq!(replay.data[4]["wave_refresh_fallback"], Value::Null);

        // A broken program response must not lose the warm board or
        // cause another online request for the program or its schedule.
        let broken = FakeGitHub::new(vec![(WAVE_PROGRAM, json!({}))], vec![]);
        app.gateway = Arc::new(Gateway::with_transport(8, HostPolicy::default(), broken).unwrap());
        app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
        app.freshness = Freshness::Fresh;
        let fallback = app.applied("stellar", &args).unwrap();
        assert_eq!(app.gateway.metrics().requests, 1);
        assert!(fallback.meta.partial);
        assert_eq!(fallback.data.as_array().unwrap().len(), 28);
        assert_eq!(fallback.data[4]["wave_lookup"], "cached");
        assert_eq!(fallback.data[4]["wave_fetched_at"], json!(old));
        assert_eq!(fallback.data[4]["wave_refresh_fallback"], "error");
    }

    #[test]
    fn applied_fills_wave_details_per_repository_and_marks_the_rest() {
        let config = Config::default();
        let (report, requests) =
            applied_through_wave(&config, 10, FakeGitHub::new(wave_answers(), vec![]));
        let rows = report.data.as_array().unwrap();
        let by_number = |number: u64| rows.iter().find(|row| row["number"] == number).unwrap();
        assert_eq!(by_number(1)["wave_id"], "wave-1");
        assert_eq!(by_number(2)["points"], 100);
        assert_eq!(by_number(1)["wave_lookup"], "fetched");
        assert_eq!(by_number(3)["wave_lookup"], "not_in_wave");
        let summary = report.meta.applications.as_ref().unwrap();
        assert_eq!(
            summary["wave_lookup"],
            json!({"cached": 0, "fetched": 2, "not_in_wave": 1,
                   "skipped_offline": 0, "skipped_budget": 0, "error": 0})
        );
        assert!(!report.meta.partial, "{:?}", report.meta.warnings);
        assert_eq!(report.meta.warnings, Vec::<String>::new());
        // The program, one search and one listing for o/r; for gone/repo,
        // a search that misses it, its GitHub title, a Wave search by that
        // title, and the program's issues, which lack it.
        assert_eq!(requests, 7);
    }

    #[test]
    fn applied_finds_the_issues_of_a_repository_the_search_misses() {
        let config = Config::default();
        // Wave's fuzzy repository search lists neither repository.
        let answers = vec![
            (WAVE_PROGRAM, json!({"id": "program-id", "slug": "stellar"})),
            (WAVE_REPOS, no_repos()),
            (
                "https://api.github.com/repos/o/r/issues/1",
                json!({"number": 1, "title": "Issue 1"}),
            ),
            // The search by title finds o/r#1, whose record carries the
            // repository's UUID, so o/r#2 comes from its listing.
            (WAVE_ISSUES, wave_page(vec![wave_issue(1)])),
            (WAVE_ISSUES, wave_page(vec![wave_issue(2), wave_issue(1)])),
            (WAVE_REPOS, no_repos()),
            (
                "https://api.github.com/repos/gone/repo/issues/3",
                json!({"number": 3, "title": "Gone issue"}),
            ),
            (WAVE_ISSUES, wave_page(Vec::new())),
            // The program has more issues than this page: #3 is unsettled.
            (
                WAVE_ISSUES,
                json!({"data": [wave_issue(2), wave_issue(1)],
                       "pagination": {"hasNextPage": true, "nextCursor": "next", "total": 500}}),
            ),
        ];
        let (report, requests) =
            applied_through_wave(&config, 20, FakeGitHub::new(answers, vec![]));
        let rows = report.data.as_array().unwrap();
        let by_number = |number: u64| rows.iter().find(|row| row["number"] == number).unwrap();
        assert_eq!(
            (&by_number(1)["wave_lookup"], &by_number(1)["wave_id"]),
            (&json!("fetched"), &json!("wave-1"))
        );
        assert_eq!(
            (&by_number(2)["wave_lookup"], &by_number(2)["points"]),
            (&json!("fetched"), &json!(100))
        );
        assert_eq!(by_number(3)["wave_lookup"], "error");
        let warnings = report.meta.warnings.join("\n");
        assert!(
            warnings.contains("could not find gone/repo#3 on Wave")
                && warnings.contains("`dwave issue show gone/repo#3`"),
            "{warnings}"
        );
        assert!(report.meta.partial);
        assert_eq!(requests, 9);
    }

    #[test]
    fn applied_says_when_the_budget_ran_out_before_wave_was_asked() {
        let config = Config::default();
        // Two requests: after the program, one is left, too few for a
        // repository search and a listing, so it is not spent.
        let (report, requests) =
            applied_through_wave(&config, 2, FakeGitHub::new(wave_answers(), vec![]));
        assert_eq!(requests, 1);
        let rows = report.data.as_array().unwrap();
        assert!(rows
            .iter()
            .all(|row| row["wave_lookup"] == "skipped_budget" && row["wave_id"].is_null()));
        assert!(report.meta.partial);
        assert!(
            report.meta.warnings.iter().any(|w| w.starts_with(
                "3 application(s) have no Wave ID or points (wave_lookup: skipped_budget)"
            ) && w.contains("--max-requests")),
            "{:?}",
            report.meta.warnings
        );
    }

    #[test]
    fn broken_pipes_are_recognized_inside_json_errors() {
        let pipe = || io::Error::from(io::ErrorKind::BrokenPipe);
        assert!(is_broken_pipe(&pipe().into()));
        assert!(is_broken_pipe(&serde_json::Error::io(pipe()).into()));
        assert!(!is_broken_pipe(
            &serde_json::Error::io(io::Error::from(io::ErrorKind::Other)).into()
        ));
        assert!(!is_broken_pipe(&anyhow!("unrelated")));
    }

    /// Answers the one GraphQL query of a check with `body`, and refuses
    /// anything else: the test never reaches the network.
    struct FakeGraphql(std::sync::Mutex<Option<Value>>);

    impl wave_core::gateway::HttpTransport for FakeGraphql {
        fn get(
            &self,
            _: &wave_core::gateway::GetRequest,
            url: &reqwest::Url,
            _: Duration,
        ) -> std::result::Result<wave_core::gateway::HttpResponse, wave_core::gateway::TransportError>
        {
            panic!("unexpected GET {url}");
        }

        fn post_graphql(
            &self,
            request: &wave_core::gateway::GraphQlRequest,
            _: &reqwest::Url,
            _: Duration,
        ) -> std::result::Result<wave_core::gateway::HttpResponse, wave_core::gateway::TransportError>
        {
            assert_eq!(request.bearer_token, "fixture-token");
            let query: Value = serde_json::from_slice(&request.body).unwrap();
            assert!(query["query"]
                .as_str()
                .unwrap()
                .contains("comments(last:20)"));
            let body = self.0.lock().unwrap().take().expect("one GraphQL query");
            Ok(wave_core::gateway::HttpResponse {
                status: 200,
                headers: Default::default(),
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
    }

    #[test]
    fn snapshot_dates_fresh_github_evidence_after_wave_lookup() {
        let config = Config::default();
        let mut app = app_without_budget(&config, Some("fixture-token"));
        // Simulate a comment posted while the command was resolving the wave.
        let applied_at = Utc::now() - TimeDelta::seconds(10);
        app.now = applied_at - TimeDelta::seconds(10);
        let mut issue = wave_issue(1);
        let id = "a20c6508-701d-44b4-af3b-8f2055cd58de";
        issue["id"] = json!(id);
        app.store.upsert_issue(&issue, app.now).unwrap();
        let gets = vec![
            (WAVE_PROGRAM, json!({"id": "program-id", "slug": "stellar"})),
            (
                "https://wave-api.drips.network/api/wave-programs/program-id/waves",
                wave_page(vec![json!({"id": "wave-7", "waveNumber": 7,
                    "startDate": app.now - TimeDelta::hours(1),
                    "endDate": app.now + TimeDelta::hours(1)})]),
            ),
        ];
        let response = json!({"data":{"r0":{"i1":{
            "state": "OPEN", "assignees": {"nodes": []},
            "closedByPullRequestsReferences": {"pageInfo": {"hasNextPage": false}, "nodes": []},
            "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []},
            "comments": {"pageInfo": {"hasPreviousPage": false}, "nodes": [{
                "author": {"login": APPLICANT, "__typename": "User"},
                "createdAt": applied_at, "body": "has applied to work on this issue"
            }]}
        }}}});
        let fake = FakeGitHub::new(gets, vec![response]);
        app.gateway = Arc::new(Gateway::with_transport(3, HostPolicy::default(), fake).unwrap());
        app.source = HttpWaveSource::new(Arc::clone(&app.gateway));
        app.engine_config.max_requests = 3;
        let report = app
            .snapshot(
                "stellar",
                id,
                args::WaveSelector::Number(7),
                Some(APPLICANT),
            )
            .unwrap();
        assert_eq!(app.gateway.metrics().requests, 3);
        assert_eq!(report.data["application"]["applied_at"], json!(applied_at));
        let as_of: DateTime<Utc> =
            serde_json::from_value(report.data["github_as_of"].clone()).unwrap();
        assert!(as_of >= applied_at, "{as_of} predates {applied_at}");
    }

    #[test]
    fn a_graphql_check_reports_applicants_and_where_wave_lags() {
        let config = Config::default();
        let mut app = app_without_budget(&config, Some("fixture-token"));
        let comment = |login: &str, at: &str, text: &str| json!({"createdAt": at, "body": text, "author": {"__typename": "User", "login": login}});
        let phrase = "has applied to work on this issue";
        let node = |state: &str, assignees: &[&str], closing: Value, comments: Value| {
            json!({
                "state": state,
                "assignees": {"nodes": assignees.iter().map(|login| json!({"login": login})).collect::<Vec<_>>()},
                "closedByPullRequestsReferences": {"nodes": closing},
                "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []},
                "comments": {"pageInfo": {"hasPreviousPage": false}, "nodes": comments},
            })
        };
        let pull =
            json!({"url": "https://github.com/o/r/pull/9", "state": "OPEN", "isDraft": false});
        let response = json!({"data": {"r0": {
            // Free on GitHub too, but two people applied through Drips.
            "i1": node("OPEN", &[], json!([]), json!([
                comment("alice", "2026-12-15T08:00:00Z", phrase),
                comment("bob", "2026-12-16T07:00:00Z", phrase),
                comment("carol", "2026-12-16T07:30:00Z", "nice idea"),
            ])),
            // Assigned with an open PR, which Wave does not show yet.
            "i2": node("OPEN", &["dana"], json!([pull]), json!([])),
            // Closed on GitHub, open on Wave.
            "i3": node("CLOSED", &[], json!([]), json!([])),
        }}});
        app.gateway = Arc::new(
            Gateway::with_transport(
                1,
                HostPolicy::default(),
                FakeGraphql(std::sync::Mutex::new(Some(response))),
            )
            .unwrap(),
        );
        let rows: Vec<_> = (1..=3)
            .map(|number| {
                json!({
                    "id": format!("issue-{number}"), "state": "open", "gitHubIssueNumber": number,
                    "repo": { "gitHubRepoFullName": "o/r" }, "assignees": [],
                    "assignedApplicant": null, "prLink": null, "pendingApplicationsCount": 0,
                })
            })
            .collect();
        let mut warnings = Vec::new();
        let (kept, check, _) = app
            .github_check(rows, CheckScope::Listed, None, None, &mut warnings)
            .unwrap();
        assert_eq!(app.gateway.metrics().requests, 1);
        assert!(warnings.is_empty(), "{warnings:?}");
        // Applicants never make the issue taken.
        assert_eq!(kept[0]["github"]["available"], true);
        assert_eq!(
            kept[0]["github"]["applications"],
            json!({"count": 2, "applicants": ["alice", "bob"], "first_at": "2026-12-15T08:00:00Z", "latest_at": "2026-12-16T07:00:00Z"})
        );
        assert_eq!(kept[0]["github_drift"], json!(["applications"]));
        assert_eq!(kept[1]["github_drift"], json!(["assignee", "pr"]));
        assert_eq!(kept[2]["github_drift"], json!(["closed"]));
        assert_eq!(
            serde_json::to_value(&check).unwrap(),
            json!({
                "filtered": false, "scope": "listed", "issues": 3, "verified": 3, "taken": 2,
                "taken_by": { "closed": 1, "assignee": 1, "closing_pr": 0, "referencing_pr": 0 },
                "removed": 0, "missing": 0, "unverified": 0, "unchecked": 0,
                "drift": 3,
                "drift_by": { "assignee": 1, "pr": 1, "closed": 1, "applications": 1 },
            })
        );
    }
}
