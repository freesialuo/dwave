mod args;
mod render;

use anyhow::{anyhow, Context, Result};
use args::{
    CacheCommand, Cli, Command, ConfigCommand, FilterArgs, GroupByArg, IssueCommand, IssuesArgs,
    PresetCommand, ProgramCommand, ReposArgs, SyncArgs, WatchCommand,
};
use chrono::{DateTime, TimeDelta, Utc};
use clap::Parser;
use render::{Report, View};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, io, process::ExitCode, sync::Arc, time::Duration};
use wave_core::{
    config::{
        default_config_path, default_db_path, parse_duration, validate_slug, Config, ConfigFile,
    },
    engine::{Engine, EngineConfig, Freshness, IssueReference, ListingOptions, Refresh},
    filter::Filter,
    gateway::{Gateway, HostPolicy},
    github::{GitHubClient, GitHubResult},
    rollup::{group_by_repo, sort_groups},
    source::{HttpWaveSource, RepoQuery},
    store::Store,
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
    let mut store = Store::open(db.map_or_else(default_db_path, |db| Ok(db.to_owned()))?)?;
    let data = match command {
        CacheCommand::Stats => to_json(store.stats()?)?,
        CacheCommand::Prune { older_than } => to_json(store.prune(cutoff(now, *older_than)?)?)?,
    };
    Ok(Report::new(View::Fields, data, Some(now)))
}

struct App<'a> {
    config: &'a Config,
    store: Store,
    gateway: Arc<Gateway>,
    source: HttpWaveSource,
    engine_config: EngineConfig,
    freshness: Freshness,
    now: DateTime<Utc>,
}

impl<'a> App<'a> {
    fn new(
        config: &'a Config,
        store: Store,
        max_requests: Option<u32>,
        freshness: Freshness,
        now: DateTime<Utc>,
    ) -> Result<Self> {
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
        };
        Ok(Self {
            config,
            store,
            source: HttpWaveSource::new(Arc::clone(&gateway)),
            gateway,
            engine_config,
            freshness,
            now,
        })
    }

    fn run(&mut self, command: &Command, program: &str) -> Result<Report> {
        match command {
            Command::Program(ProgramCommand::Show { .. }) => {
                let freshness = self.freshness;
                let refresh = self.engine().program(program, freshness)?;
                Ok(report_for(View::Fields, refresh)?.program(program))
            }
            Command::Waves { current } => self.waves(program, *current),
            Command::Repos(args) => self.repos(program, args),
            Command::Issues(args) => self.issues(program, args),
            Command::Sync(args) => self.sync(program, args),
            Command::Issue(IssueCommand::Show { reference, github }) => {
                self.issue(program, reference, *github)
            }
            Command::Watch(command) => self.watch(program, command),
            _ => unreachable!("local commands are handled before opening the engine"),
        }
    }

    fn engine(&mut self) -> Engine<'_, HttpWaveSource> {
        Engine::new(&mut self.store, &self.source, self.engine_config.clone())
    }

    fn github(&self) -> Result<GitHubClient> {
        Ok(GitHubClient::new(
            Arc::clone(&self.gateway),
            parse_duration(&self.config.github_ttl)?,
        ))
    }

    fn waves(&mut self, program: &str, current: bool) -> Result<Report> {
        let freshness = self.freshness;
        let mut engine = self.engine();
        let resolved = engine.program(program, freshness)?;
        let id = issue_id(&resolved.data).context("program response missing its ID")?;
        let mut refresh = engine.waves(id, freshness)?;
        let now = self.now;
        if current {
            refresh.data.retain(|wave| active_wave(wave, now));
        }
        refresh.warnings.extend(resolved.warnings);
        refresh.partial |= resolved.partial;
        Ok(report_for(View::Waves { now }, refresh)?.program(program))
    }

    fn repos(&mut self, program: &str, args: &ReposArgs) -> Result<Report> {
        let freshness = self.freshness;
        let mut engine = self.engine();
        let resolved = engine.program(program, freshness)?;
        let id = issue_id(&resolved.data).context("program response missing its ID")?;
        let query = RepoQuery {
            search: args.search.clone(),
            languages: args.languages.clone(),
            sort: Some(args.sort.into()),
            limit: args.limit,
            page: args.page,
        };
        let refresh = engine.repos(id, &query, freshness)?;
        let count = refresh.data.data.len() as u64;
        // Rows on a later page also prove the earlier pages were full.
        let seen = if count == 0 {
            0
        } else {
            u64::from(args.page - 1) * u64::from(args.limit) + count
        };
        let total = refresh.data.total.unwrap_or(seen).max(seen);
        let mut report = Report::new(View::Repos, Value::Array(refresh.data.data), refresh.as_of)
            .program(program);
        let mut page = render::Page::new(args.page, args.limit, total);
        // Without a total the seen rows are only a lower bound, so keep
        // Wave's own continuation flag instead of stopping here.
        if refresh.data.total.is_none() && refresh.data.has_next {
            page.next_page = args.page.checked_add(1);
            page.pages = page.pages.max(u64::from(args.page) + 1);
        }
        report.page = Some(page);
        report.meta.partial = refresh.partial || resolved.partial;
        report.meta.warnings = refresh.warnings;
        report.meta.warnings.extend(resolved.warnings);
        Ok(report)
    }

    fn issues(&mut self, program: &str, args: &IssuesArgs) -> Result<Report> {
        // Without --limit every group is on page 1, so a later page is empty.
        if args.group_by.is_some() && args.limit.is_none() && args.page > 1 {
            return Err(usage(anyhow!(
                "--page with --group-by needs --limit; without it every group is on page 1"
            )));
        }
        let filter = self.filter(args.preset.as_deref(), &args.filter)?;
        // Rollups and --all read the whole matching set; the page applies to
        // the groups, not to the issues.
        let whole = args.all || args.group_by.is_some();
        let options = ListingOptions {
            freshness: self.freshness,
            sort: args.sort(),
            limit: match args.limit {
                Some(limit) if !whole => limit,
                _ => IssuesArgs::DEFAULT_LIMIT,
            },
            page: if whole { 1 } else { args.page },
            new_since_last: args.new_since_last,
            full: args.full,
            sync: false,
            all: whole,
        };
        if args.explain {
            return self.explain(program, &filter, options);
        }
        let listing = self.engine().list(program, &filter, options)?;
        let changed = args.new_since_last && !listing.data.is_empty();
        let mut report = if let Some(GroupByArg::Repo) = args.group_by {
            let mut groups = group_by_repo(&listing.data);
            if args.sort.is_some() {
                sort_groups(&mut groups, &listing.data, args.sort());
            }
            let total = groups.len() as u64;
            let limit = args
                .limit
                .unwrap_or_else(|| u32::try_from(total).unwrap_or(u32::MAX).max(1));
            let shown: Vec<_> = groups
                .into_iter()
                .skip(
                    usize::try_from(u64::from(args.page - 1) * u64::from(limit))
                        .unwrap_or(usize::MAX),
                )
                .take(limit as usize)
                .collect();
            let view = View::RepoRollup {
                issues: listing.total,
            };
            let mut report = Report::new(view, to_json(shown)?, listing.as_of).program(program);
            report.page = Some(render::Page::new(args.page, limit, total));
            report
        } else {
            let (page, limit) = if args.all {
                (1, u32::try_from(listing.total).unwrap_or(u32::MAX).max(1))
            } else {
                (args.page, options.limit)
            };
            let mut report = Report::new(View::Issues, Value::Array(listing.data), listing.as_of)
                .program(program);
            report.page = Some(render::Page::new(page, limit, listing.total));
            report
        };
        if let Some(page) = &mut report.page {
            page.total_exact = listing.total_exact;
        }
        report.meta.partial = listing.partial;
        report.meta.warnings = listing.warnings;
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
        if let Some(issues) = report
            .data
            .as_array_mut()
            .filter(|issues| args.github && !issues.is_empty())
        {
            let client = self.github()?;
            for issue in issues {
                self.enrich(&client, issue, &mut report.meta)?;
            }
        }
        report.failed_check = args.new_since_last && report.meta.partial;
        Ok(report)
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
            return self.explain(program, &filter, options);
        }
        let listing = self.engine().list(program, &filter, options)?;
        let mut report = Report::new(
            View::Plan,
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

    fn explain(
        &mut self,
        program: &str,
        filter: &Filter,
        options: ListingOptions,
    ) -> Result<Report> {
        let (plan, warnings) = self.engine().explain_measured(program, filter, options)?;
        let mut report = Report::new(View::Plan, to_json(plan)?, Some(self.now)).program(program);
        report.meta.warnings = warnings;
        Ok(report)
    }

    fn issue(&mut self, program: &str, reference: &str, github: bool) -> Result<Report> {
        let freshness = self.freshness;
        let refresh = self.resolve_issue(program, reference, freshness)?;
        let mut report = report_for(View::Issue, refresh)?.program(program);
        if github {
            let client = self.github()?;
            self.enrich(&client, &mut report.data, &mut report.meta)?;
        }
        Ok(report)
    }

    fn enrich(
        &self,
        client: &GitHubClient,
        issue: &mut Value,
        meta: &mut render::Meta,
    ) -> Result<()> {
        let enrichment = match client.enrich_issue(&self.store, issue, self.freshness, self.now) {
            Ok(enrichment) => enrichment,
            Err(error) => GitHubResult {
                partial: true,
                warnings: vec![format!("GitHub enrichment failed: {error:#}")],
                ..GitHubResult::default()
            },
        };
        if let Some(fields) = issue.as_object_mut() {
            fields.insert("github".into(), to_json(enrichment.status)?);
            fields.insert("github_as_of".into(), to_json(enrichment.as_of)?);
        }
        meta.partial |= enrichment.partial;
        meta.warnings.extend(enrichment.warnings);
        Ok(())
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
            WatchCommand::List => (View::WatchList, to_json(self.store.watchlist()?)?),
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

fn active_wave(wave: &Value, now: DateTime<Utc>) -> bool {
    let timestamp = |field| {
        DateTime::parse_from_rfc3339(wave.get(field)?.as_str()?)
            .ok()
            .map(|date| date.with_timezone(&Utc))
    };
    let start = timestamp("startDate");
    let end = timestamp("endDate");
    if start.is_some_and(|start| now < start) || end.is_some_and(|end| now >= end) {
        return false;
    }
    let status = wave
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match status.as_str() {
        "active" | "current" | "ongoing" | "in_progress" | "in-progress" => true,
        "closed" | "ended" | "completed" | "cancelled" | "canceled" => false,
        _ => start.is_some() && end.is_some(),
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
}
