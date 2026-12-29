//! `dwave applied`, `issues --exclude-applied`, and `watch list --applied`:
//! the issues the user applied to, found on GitHub (see
//! [`wave_core::applied`]).

mod reconcile;
mod summary;
mod timeline;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Number, Value};
use wave_core::{
    applications::ApplicantWave,
    applied::{
        applicant_login, cached_comment_check, cancelled, parse_since, slot, status, summarize,
        summarize_slots, validate_login, Application, AppliedClient, AppliedList, ChangeScan,
        CommentCheck, Slot, Window, COMMENT_BATCH, REST_COMMENT_PAGES,
    },
    config::parse_duration,
    engine::{Freshness, Refresh, WaveLookup},
    filter::{Bound, Filter, Measured},
    github::issue_reference,
    rollup::weighted_points,
};

use crate::{
    active_wave,
    args::{AppliedArgs, WaveSelector},
    issue_id,
    render::{Report, View},
    to_json, usage, wave_time, App,
};

/// The applications an `issues --exclude-applied` run leaves out.
pub(crate) struct Exclusion {
    login: String,
    list: AppliedList,
    /// Applications by lower-case `owner/name` and number: search hits,
    /// less those whose comments were read and hold no application of the
    /// user's.
    keys: BTreeSet<(String, u64)>,
    /// Rows left out because the search lists them.
    excluded: u64,
    /// Listed rows left out because their comments show an application
    /// that search had not indexed yet.
    confirmed: u64,
    /// Listed rows whose comments could not be read.
    unconfirmed: u64,
    /// Search hits whose cached read found no application but was too old
    /// to trust (older than `github_ttl`, or `--fresh`), and that were read
    /// again this run.
    rechecked: u64,
    /// Search hits left out as applications because their only read that
    /// found no application was too old to trust and was not repeated:
    /// offline, with `--group-by`, or when the budget ran out.
    assumed: u64,
    /// Search hits whose read that found no application is too old to
    /// trust, before any recheck.
    stale: u64,
    /// Search hits read again this run that still hold no application:
    /// settled, so the listed rows' comments are not read twice.
    reread: BTreeSet<(String, u64)>,
}

impl Exclusion {
    fn key(repo: &str, number: u64) -> (String, u64) {
        (repo.to_ascii_lowercase(), number)
    }

    fn contains(&self, issue: &Value) -> bool {
        issue_reference(issue)
            .is_some_and(|(repo, number)| self.keys.contains(&Self::key(&repo, number)))
    }

    /// The applications a listing with `filter` could drop: the rows a
    /// page reads past its end so that it still fills.
    pub(crate) fn lookahead(&self, filter: &Filter) -> u64 {
        self.relevant(filter).count() as u64
    }

    fn relevant<'a>(&'a self, filter: &'a Filter) -> impl Iterator<Item = &'a Application> {
        // Exclusion matches repository and number regardless of GitHub state:
        // Wave can still list an application GitHub now describes as closed.
        self.list.applications.iter().filter(move |app| {
            self.keys.contains(&Self::key(&app.repo, app.number))
                && (filter.repos.is_empty()
                    || filter
                        .repos
                        .iter()
                        .any(|repo| repo.eq_ignore_ascii_case(&app.repo)))
        })
    }

    /// Leaves out the rows the search lists. Returns the rest and the Wave
    /// ids left out.
    pub(crate) fn exclude(&mut self, issues: Vec<Value>) -> (Vec<Value>, Vec<String>) {
        let mut ids = Vec::new();
        let kept = issues
            .into_iter()
            .filter(|issue| {
                let applied = self.contains(issue);
                if applied {
                    ids.extend(issue["id"].as_str().map(str::to_owned));
                }
                !applied
            })
            .collect();
        self.excluded += ids.len() as u64;
        (kept, ids)
    }

    /// Whether applications that a listing with `filter` could include
    /// were not among the `seen` rows it read.
    pub(crate) fn unseen(&self, filter: &Filter) -> bool {
        self.lookahead(filter) > self.excluded
    }

    pub(crate) fn warnings(&mut self) -> (Vec<String>, bool) {
        (std::mem::take(&mut self.list.warnings), self.list.partial)
    }

    /// Listed rows whose comments could not be read, so they may be
    /// applications.
    pub(crate) fn unconfirmed(&self) -> u64 {
        self.unconfirmed
    }

    /// Search hits whose read that found no application is too old to
    /// trust: a run that reads comments reads theirs again.
    pub(crate) fn stale(&self) -> u64 {
        self.stale
    }

    /// `meta.applied_check`.
    pub(crate) fn meta(&self) -> Value {
        json!({
            "login": self.login,
            "applications": self.keys.len(),
            "excluded": self.excluded,
            "confirmed": self.confirmed,
            "unconfirmed": self.unconfirmed,
            "rechecked": self.rechecked,
            "assumed_applied": self.assumed,
            "as_of": self.list.as_of,
            "complete": self.list.complete,
        })
    }
}

pub(crate) struct SelectedWave {
    pub(crate) measured: Measured,
    pub(crate) resolved: Refresh<Value>,
    pub(crate) program_id: String,
    pub(crate) wave: Value,
    pub(crate) schedule_as_of: Option<DateTime<Utc>>,
    pub(crate) fallback: Option<WaveLookup>,
}

impl SelectedWave {
    pub(crate) fn applicant_window(&self, now: DateTime<Utc>) -> Result<ApplicantWave> {
        let number = self.wave["waveNumber"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("the wave has no valid number")?;
        let since =
            wave_time(&self.wave["startDate"]).context("the wave has no valid start date")?;
        let until = wave_time(&self.wave["endDate"]).context("the wave has no valid end date")?;
        anyhow::ensure!(since < until, "the wave must end after it starts");
        if since > now {
            return Err(usage(anyhow!("wave {number} has not started yet")));
        }
        Ok(ApplicantWave {
            number,
            since,
            until,
        })
    }
}

impl App<'_> {
    pub(crate) fn applied_client(&self) -> Result<AppliedClient> {
        let gateway = std::sync::Arc::clone(&self.gateway);
        let ttl = parse_duration(&self.config.github_ttl)?;
        Ok(match &self.github_token {
            Some(token) => AppliedClient::with_token(gateway, ttl, token.clone()),
            None => AppliedClient::new(gateway, ttl),
        })
    }

    /// `dwave applied`.
    pub(crate) fn applied(&mut self, program: &str, args: &AppliedArgs) -> Result<Report> {
        if let Some(user) = &args.user {
            validate_login(user).map_err(usage)?;
        }
        let mut warnings = Vec::new();
        let mut partial = false;
        let review = args.reconcile || args.summary;
        let recent = args.changes || review || args.timeline;
        let selected = args
            .wave
            .map(|wave| self.selected_wave(program, wave, recent, &mut warnings, &mut partial))
            .transpose()?;
        let wave = selected.as_ref().map(|selection| &selection.wave);
        let fallback = selected.as_ref().and_then(|selection| selection.fallback);
        let freshness = if fallback.is_some() {
            Freshness::Offline
        } else {
            self.freshness
        };
        let window = match (wave, &args.since) {
            (Some(wave), _) => Some(Window {
                since: wave_time(&wave["startDate"]).context("the wave has no start date")?,
                until: wave_time(&wave["endDate"]),
            }),
            (None, Some(since)) => Some(Window {
                since: parse_since(since, self.now).map_err(usage)?,
                until: None,
            }),
            (None, None) => None,
        };
        let client = self.applied_client()?;
        let login = client.login(&self.store, args.user.as_deref(), true, freshness, self.now)?;
        let list = client.applications(&self.store, &login, freshness, self.now)?;
        warnings.extend(list.warnings.iter().cloned());
        partial |= list.partial;
        if let (Some(_), Some(window), Some(as_of)) = (wave, window, list.as_of) {
            if as_of < window.since {
                partial = true;
                warnings.push(
                    "the cached GitHub search predates the selected wave, so remaining slots are unknown. Refresh the search online".to_owned(),
                );
            }
        }
        let mut search_as_of = list.as_of.filter(|_| !partial && list.complete);
        if recent
            && freshness == Freshness::Offline
            && Freshness::Default.allows_fetch(
                search_as_of,
                parse_duration(&self.config.github_ttl)?,
                self.now,
            )
        {
            search_as_of = None;
            partial = true;
        }
        if args.timeline {
            let mut report = self.timeline(
                wave.context("--timeline requires --wave")?,
                window.context("--timeline requires a window")?,
                &list,
                freshness,
            )?;
            report.meta.partial |= partial;
            warnings.append(&mut report.meta.warnings);
            report.meta.warnings = warnings;
            return Ok(report.program(program));
        }
        // Reading the comments dates each application and drops issues
        // where the user only commented while someone else applied.
        let references: Vec<_> = list
            .applications
            .iter()
            .map(|app| (app.repo.clone(), app.number))
            .collect();
        let batch = client.comments_in_window(
            &self.store,
            &login,
            &references,
            freshness,
            self.now,
            window,
        )?;
        warnings.extend(batch.warnings);
        partial |= batch.partial;
        let mut kept = Vec::new();
        let mut undated = 0;
        for (app, check) in list.applications.iter().zip(batch.results) {
            let mut app = app.clone();
            match check {
                CommentCheck::Applied(at) => app.applied_at = Some(at),
                CommentCheck::NotApplied => continue,
                CommentCheck::Unknown if recent || window.is_some() => app.applied_at = None,
                CommentCheck::Unknown => {}
            }
            if let Some(window) = &window {
                match window.contains(&app) {
                    Some(false) => continue,
                    Some(true) => {}
                    None => undated += 1,
                }
            }
            kept.push(app);
        }
        if args.summary {
            let mut seen = BTreeSet::new();
            kept.retain(|app| seen.insert((app.repo.to_ascii_lowercase(), app.number)));
        }
        // The Wave issue of each application: cached, or looked up by
        // repository within the budget.
        let references: Vec<_> = kept
            .iter()
            .map(|app| (app.repo.clone(), app.number))
            .collect();
        let program_id = selected
            .as_ref()
            .map(|selection| selection.program_id.as_str());
        let mut changes = args
            .changes
            .then(|| ChangeScan::new(!partial && undated == 0, search_as_of));
        let mut reconciliation = wave
            .filter(|_| review)
            .map(|wave| reconcile::Reconciliation::new(wave, &login, search_as_of.is_some()));
        let mut groups = args.summary.then(summary::Groups::default);
        let lookup = if recent {
            self.engine().issues_by_github_recent(
                program,
                program_id.context("application checks require --wave")?,
                &references,
                freshness,
            )?
        } else {
            self.engine()
                .issues_by_github_detailed(program, program_id, &references, freshness)?
        };
        warnings.extend(lookup.warnings);
        let mut counts = WaveLookupCounts::default();
        let mut points = PointTotals::default();
        let mut org_points = BTreeMap::<String, PointTotals>::new();
        let mut rows = Vec::new();
        for (app, mut detail) in kept.into_iter().zip(lookup.results) {
            // A schedule failure forced the lookup offline. Report the
            // original cause for both cache hits and misses.
            if let Some(reason) = fallback {
                match detail.how {
                    WaveLookup::Cached => detail.fallback = Some(reason),
                    WaveLookup::SkippedOffline => detail.how = reason,
                    _ => {}
                }
            }
            counts.add(detail.how, &app);
            partial |= detail.fallback.is_some();
            let issue = detail.issue.as_ref().unwrap_or(&Value::Null);
            let applicant = applicant_login(&issue["assignedApplicant"]);
            let state = status(&app, &login, applicant);
            let slot = if detail.how == WaveLookup::NotInWave {
                Slot::NOT_IN_WAVE
            } else {
                slot(&app, &login, issue)
            };
            if let Some(scan) = &mut changes {
                scan.observe(&app, &login, &detail, slot, list.assignees_verified(&app));
            }
            let weighted = weighted_points(issue);
            let uncertain = review
                && (search_as_of.is_none()
                    || app.applied_at.is_none()
                    || detail.fallback.is_some()
                    || (issue["assignedApplicant"].is_null() && !list.assignees_verified(&app)));
            let bucket = if uncertain {
                None
            } else {
                point_bucket(&app, &login, issue, applicant, wave)
            };
            points.add(bucket, issue, weighted);
            org_points
                .entry(app.org().to_ascii_lowercase())
                .or_default()
                .add(bucket, issue, weighted);
            let mut record = to_json(&app)?;
            record["org"] = json!(app.org());
            record["status"] = to_json(state)?;
            record["waiting"] = json!(slot.waiting);
            record["counts_toward_limit"] = json!(slot.counts_toward_limit);
            record["slot_reason"] = json!(slot.slot_reason);
            record["wave_id"] = issue["id"].clone();
            record["points"] = issue["points"].clone();
            record["points_multiplier"] = match issue["pointsMultiplier"].as_f64() {
                Some(factor) if factor < 0.0 => json!(0),
                Some(_) => issue["pointsMultiplier"].clone(),
                None if weighted.is_some() => json!(1),
                None => Value::Null,
            };
            record["weighted_points"] = json!(weighted);
            record["points_earned"] = match bucket {
                Some(PointBucket::Earned) => issue["pointsEarned"].clone(),
                _ => Value::Null,
            };
            record["points_bucket"] = to_json(bucket)?;
            record["wave_lookup"] = to_json(detail.how)?;
            record["wave_fetched_at"] = to_json(detail.fetched_at)?;
            record["wave_refresh_fallback"] = to_json(detail.fallback)?;
            if let Some(check) = &mut reconciliation {
                check.observe(
                    &app,
                    issue,
                    bucket,
                    &mut record,
                    list.assignees_verified(&app),
                );
            }
            if let Some(groups) = &mut groups {
                use wave_core::applied::{owner, Owner};
                let assignment = if uncertain || issue.is_null() {
                    Owner::Unknown
                } else {
                    owner(&app, &login, issue)
                };
                groups.observe(&app, assignment, slot, &record, issue, bucket);
            }
            rows.push((app, state, slot, record));
        }
        partial |= counts.skipped_budget + counts.error > 0;
        partial |= review && (counts.skipped_offline > 0 || undated > 0);
        warnings.extend(counts.warnings());
        if undated > 0 {
            warnings.push(format!(
                "{undated} application(s) are counted in the window without a known date, because their comments could not be read"
            ));
        }
        rows.sort_by(|(left, ..), (right, ..)| {
            right
                .applied_at
                .is_some()
                .cmp(&left.applied_at.is_some())
                .then_with(|| right.applied_at.cmp(&left.applied_at))
                .then_with(|| right.updated_at.cmp(&left.updated_at))
                .then_with(|| {
                    left.repo
                        .to_ascii_lowercase()
                        .cmp(&right.repo.to_ascii_lowercase())
                })
                .then_with(|| left.number.cmp(&right.number))
        });
        let summary = summarize(
            &login,
            rows.iter().map(|(app, state, ..)| (app.org(), *state)),
        );
        let scope = match wave {
            Some(wave) if active_wave(wave, self.now) => "active_wave",
            Some(_) => "other_wave",
            None if args.since.is_some() => "since",
            None => "all",
        };
        let slots = summarize_slots(
            rows.iter().map(|(app, _, slot, _)| (app.org(), *slot)),
            wave.is_some(),
            scope == "active_wave"
                && !partial
                && list.complete
                && undated == 0
                && counts.skipped_offline == 0,
        );
        warnings.extend(slots.warnings());
        let mut summary = to_json(&summary)?;
        summary["slots"] = to_json(&slots)?;
        summary["slots"]["scope"] = json!(scope);
        summary["points"] = to_json(points)?;
        for org in summary["orgs"].as_array_mut().into_iter().flatten() {
            let key = org["org"].as_str().unwrap_or_default().to_ascii_lowercase();
            org["points"] = to_json(org_points.get(&key))?;
            if wave.is_some() {
                org["wave_assigned"] = json!(slots.org_assigned(&key));
            }
        }
        summary["window"] = to_json(window)?;
        summary["wave_lookup"] = counts.meta();
        let mut report = if let Some(mut scan) = changes {
            if args.github && search_as_of.is_some() {
                scan.check_prs(
                    &self.store,
                    &self.github()?,
                    freshness,
                    parse_duration(&self.config.github_ttl)?,
                    self.now,
                    &mut warnings,
                );
            } else if search_as_of.is_some() {
                scan.check_cached_statuses(&self.store, &self.github()?, self.now, &mut warnings);
            }
            let wave_number = wave
                .and_then(|wave| wave["waveNumber"].as_u64())
                .context("the selected wave has no wave number")?;
            let (check, pending) = scan.record_with_pending(
                &mut self.store,
                program_id.context("--changes requires --wave")?,
                wave_number,
                &login,
                slots.remaining,
                &mut warnings,
            )?;
            summary["changes"] = json!({
                "wave_number": wave_number, "seeded": check.seeded, "complete": check.complete,
            });
            if !pending.is_empty() {
                summary["changes"]["pending"] = Value::Array(pending);
            }
            if !check.gaps.is_empty() {
                summary["changes"]["gaps"] = Value::Array(check.gaps);
            }
            if args.github {
                let coverage = check.github.unwrap_or_default();
                partial |= !coverage.complete;
                summary["changes"]["complete"] = json!(check.complete && coverage.complete);
                summary["changes"]["github"] = to_json(coverage)?;
            }
            if check.missing > 0 {
                warnings.push(format!(
                    "{} previously observed application(s) are missing. Their last observations are retained. Retry with --fresh. If they remain missing, use --db with a new path to start an independent baseline without changing this one",
                    check.missing
                ));
            }
            if !check.complete {
                partial = true;
                summary["slots"]["remaining"] = Value::Null;
                warnings.push("Application changes are incomplete. Missing, stale or uncertain evidence cannot establish a release. Retry with --fresh to check again".into());
            }
            let changed = !check.events.is_empty();
            let mut report = Report::new(
                View::ApplicationChanges,
                Value::Array(check.events),
                list.as_of,
            );
            report.changed = changed;
            report.failed_check = partial;
            report
        } else if let Some(groups) = groups {
            summary = json!({
                "login": login, "wave_number": wave.context("--summary requires --wave")?["waveNumber"],
                "window": window, "wave_lookup": counts.meta(),
            });
            Report::new(View::ApplicationSummary, groups.rows(), list.as_of)
        } else if let Some(check) = reconciliation {
            summary["reconciliation"] = check.summary();
            let records = rows.into_iter().map(|(.., record)| record).collect();
            Report::new(View::Reconcile, Value::Array(records), list.as_of)
        } else {
            let records = rows.into_iter().map(|(.., record)| record).collect();
            Report::new(View::Applied, Value::Array(records), list.as_of)
        };
        report.meta.applications = Some(summary);
        report.meta.warnings = warnings;
        report.meta.partial = partial;
        Ok(report.program(program))
    }

    /// The selected wave supplies both the application window and the reward identity.
    pub(crate) fn selected_wave(
        &mut self,
        program: &str,
        wave: WaveSelector,
        require_recent: bool,
        warnings: &mut Vec<String>,
        partial: &mut bool,
    ) -> Result<SelectedWave> {
        let freshness = self.freshness;
        let now = self.now;
        let gateway = std::sync::Arc::clone(&self.gateway);
        let start = gateway.metrics().requests;
        let mut measured = Measured::default();
        let mut engine = self.engine();
        let mut schedule = |policy| -> Result<_> {
            let resolved = engine.program(program, policy)?;
            if resolved.as_of.is_none() {
                anyhow::bail!(
                    "cannot resolve the program: {}",
                    resolved.warnings.join(", ")
                );
            }
            let before_waves = gateway.metrics().requests;
            measured.program |=
                before_waves > start && !resolved.partial && policy != Freshness::Offline;
            let id = issue_id(&resolved.data).context("program response missing its ID")?;
            let waves = engine.waves(id, policy)?;
            if waves.as_of.is_none() {
                anyhow::bail!(
                    "cannot resolve the wave schedule: {}",
                    waves.warnings.join(", ")
                );
            }
            measured.schedule = Some(gateway.metrics().requests > before_waves && !waves.partial);
            Ok((id.to_owned(), resolved, waves))
        };
        // If the forced read failed before issue lookup, only a cached
        // schedule can select the wave. Serve this run from cache as well.
        let mut fallback = None;
        let (program_id, resolved, waves) = match schedule(freshness) {
            Ok(data) => data,
            Err(error) if freshness == Freshness::Fresh => {
                let Ok((id, program, waves)) = schedule(Freshness::Offline) else {
                    return Err(error);
                };
                if waves.as_of.is_none() {
                    return Err(error);
                }
                warnings.push(format!(
                    "Wave schedule refresh failed ({error:#}). Using the cached schedule"
                ));
                fallback = Some(WaveLookup::Error);
                *partial = true;
                (id, program, waves)
            }
            Err(error) => return Err(error),
        };
        if freshness == Freshness::Fresh && (resolved.partial || waves.partial) {
            fallback = Some(WaveLookup::SkippedBudget);
        }
        if require_recent
            && freshness == Freshness::Offline
            && (Freshness::Default.allows_fetch(
                resolved.as_of,
                self.engine_config.program_ttl,
                now,
            ) || Freshness::Default.allows_fetch(
                waves.as_of,
                self.engine_config.waves_ttl,
                now,
            ))
        {
            *partial = true;
            fallback = Some(WaveLookup::SkippedOffline);
        }
        warnings.extend(resolved.warnings.iter().cloned());
        warnings.extend(waves.warnings);
        *partial |= resolved.partial || waves.partial;
        let schedule_missing = |message| {
            if waves.partial {
                anyhow!("the Wave schedule is incomplete; rerun online to select this wave")
            } else {
                usage(message)
            }
        };
        let selected = match wave {
            WaveSelector::Current => waves
                .data
                .into_iter()
                .find(|wave| active_wave(wave, now))
                .ok_or_else(|| {
                    schedule_missing(anyhow!("no wave is active now; see `dwave waves`"))
                }),
            WaveSelector::Number(number) => waves
                .data
                .into_iter()
                .find(|wave| wave["waveNumber"] == number)
                .ok_or_else(|| {
                    schedule_missing(anyhow!(
                        "wave {number} is not in the program's schedule; see `dwave waves`"
                    ))
                }),
        }?;
        measured.requests = u64::from(gateway.metrics().requests - start);
        Ok(SelectedWave {
            measured,
            resolved,
            program_id,
            wave: selected,
            schedule_as_of: waves.as_of,
            fallback,
        })
    }

    /// The applications `issues --exclude-applied` leaves out. With
    /// `freshness` offline it reads the cache only. A search hit whose
    /// comments were read and hold no application of the user's is an
    /// issue they only commented on, while that read is recent (see
    /// [`AppliedClient::trusts_negative`]). An older read is repeated when
    /// `recheck` allows (not for `--group-by`), within the budget; where it
    /// is not, the search hit counts as an application.
    pub(crate) fn exclusion(&self, freshness: Freshness, recheck: bool) -> Result<Exclusion> {
        let client = self.applied_client()?;
        let login = client
            .login(&self.store, None, false, freshness, self.now)
            .map_err(|error| {
                anyhow!("--exclude-applied needs the GitHub login of your token: {error:#}")
            })?;
        let mut list = client.applications(&self.store, &login, freshness, self.now)?;
        let mut keys = BTreeSet::new();
        let mut stale = Vec::new();
        for app in &list.applications {
            match cached_comment_check(&self.store, &login, &app.repo, app.number)? {
                // Only commented on, by a read recent enough to trust.
                Some((CommentCheck::NotApplied, at))
                    if client.trusts_negative(at, self.freshness, self.now) => {}
                // Settled below: read again, or counted as applied.
                Some((CommentCheck::NotApplied, _)) => stale.push((app.repo.clone(), app.number)),
                _ => {
                    keys.insert(Exclusion::key(&app.repo, app.number));
                }
            }
        }
        let mut exclusion = Exclusion {
            login,
            list: AppliedList::default(),
            keys,
            excluded: 0,
            confirmed: 0,
            unconfirmed: 0,
            rechecked: 0,
            assumed: 0,
            stale: stale.len() as u64,
            reread: BTreeSet::new(),
        };
        let checks = if recheck && freshness != Freshness::Offline && !stale.is_empty() {
            let batch =
                client.comments(&self.store, &exclusion.login, &stale, freshness, self.now)?;
            list.warnings.extend(batch.warnings);
            list.partial |= batch.partial;
            batch.results
        } else {
            vec![CommentCheck::Unknown; stale.len()]
        };
        for ((repo, number), check) in stale.into_iter().zip(checks) {
            match check {
                CommentCheck::NotApplied => {
                    exclusion.rechecked += 1;
                    exclusion.reread.insert(Exclusion::key(&repo, number));
                }
                CommentCheck::Applied(_) => {
                    exclusion.rechecked += 1;
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
                CommentCheck::Unknown => {
                    exclusion.assumed += 1;
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
            }
        }
        if exclusion.assumed > 0 {
            let why = if freshness == Freshness::Offline {
                "offline mode cannot read them again"
            } else if !recheck {
                "--group-by reads no comments"
            } else {
                "they could not be read again (see the other warnings)"
            };
            list.warnings.push(format!(
                "{} issue(s) GitHub search lists as applied to are left out as applications, although your comments there once showed no application: that read is older than github_ttl (or --fresh was given) and {why}; rerun online without --group-by to check them again",
                exclusion.assumed
            ));
        }
        exclusion.list = list;
        Ok(exclusion)
    }

    /// Reads the comments of the listed issues the search did not list,
    /// and leaves out the ones the user applied to: search lags behind new
    /// comments. A `--github` check already read the last comments of each
    /// issue (`github.applications`); where that settles it, no request is
    /// made. Bounded by the rows given and the request budget.
    pub(crate) fn confirm_listed(
        &self,
        exclusion: &mut Exclusion,
        issues: Vec<Value>,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<Value>> {
        let mut issues = issues;
        issues.retain(|issue| match checked_applicant(issue, &exclusion.login) {
            Some(true) => {
                exclusion.confirmed += 1;
                if let Some((repo, number)) = issue_reference(issue) {
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
                false
            }
            _ => true,
        });
        let settled: Vec<bool> = issues
            .iter()
            .map(|issue| {
                checked_applicant(issue, &exclusion.login) == Some(false)
                    || issue_reference(issue).is_some_and(|(repo, number)| {
                        exclusion.reread.contains(&Exclusion::key(&repo, number))
                    })
            })
            .collect();
        let references: Vec<_> = issues
            .iter()
            .zip(&settled)
            .filter(|(_, settled)| !**settled)
            .filter_map(|(issue, _)| issue_reference(issue))
            .collect();
        if references.is_empty() {
            Self::warn_confirmed(exclusion, warnings);
            return Ok(issues);
        }
        let client = self.applied_client()?;
        let batch = client.comments(
            &self.store,
            &exclusion.login,
            &references,
            self.freshness,
            self.now,
        )?;
        warnings.extend(batch.warnings);
        let mut checks = references.into_iter().zip(batch.results);
        let mut kept = Vec::with_capacity(issues.len());
        for (issue, settled) in issues.into_iter().zip(settled) {
            if settled || issue_reference(&issue).is_none() {
                kept.push(issue);
                continue;
            }
            let ((repo, number), check) = checks.next().expect("one check per reference");
            match check {
                CommentCheck::Applied(_) => {
                    exclusion.confirmed += 1;
                    exclusion.keys.insert(Exclusion::key(&repo, number));
                }
                CommentCheck::NotApplied => kept.push(issue),
                CommentCheck::Unknown => {
                    exclusion.unconfirmed += 1;
                    kept.push(issue);
                }
            }
        }
        Self::warn_confirmed(exclusion, warnings);
        if exclusion.unconfirmed > 0 {
            warnings.push(format!(
                "{} listed issue(s) could not be checked for an application made in the last few minutes (GitHub search lags behind new comments); see the other warnings",
                exclusion.unconfirmed
            ));
        }
        Ok(kept)
    }

    fn warn_confirmed(exclusion: &Exclusion, warnings: &mut Vec<String>) {
        if exclusion.confirmed > 0 {
            warnings.push(format!(
                "{} listed issue(s) were left out because their comments show your application, which GitHub search had not indexed yet; the page holds fewer rows",
                exclusion.confirmed
            ));
        }
    }

    /// Adds what `--exclude-applied` would spend to an explained plan:
    /// `rows` is how many listed issues the run reads comments of (`None`
    /// when unknown), and `recheck` how many search hits it reads again
    /// because their read that found no application is too old. Makes no
    /// request.
    pub(crate) fn explain_applied(
        &self,
        report: &mut Report,
        rows: Option<u64>,
        recheck: u64,
    ) -> Result<()> {
        let client = self.applied_client()?;
        let search = client.search_cost(&self.store, None, self.freshness, self.now)?;
        let offline = self.freshness == Freshness::Offline;
        let comments = if offline {
            Some(0)
        } else if search.authenticated {
            rows.map(|rows| {
                rows.div_ceil(COMMENT_BATCH as u64) + recheck.div_ceil(COMMENT_BATCH as u64)
            })
        } else {
            rows.map(|rows| (rows + recheck) * REST_COMMENT_PAGES as u64)
        };
        let requests = match (search.search, comments) {
            (Some(search_pages), Some(comments)) => Some(search.identity + search_pages + comments),
            _ => None,
        };
        let bound = match (requests, search.search) {
            (None, _) => Bound::Unknown,
            (Some(0), _) => Bound::Exact,
            (Some(_), Some(_)) if comments == Some(0) && search.cached => Bound::Exact,
            _ => Bound::AtMost,
        };
        let cost = json!({
            "requests": requests,
            "bound": bound,
            "identity": search.identity,
            "search": search.search,
            "comments": comments,
            "cached": search.cached,
            "authenticated": search.authenticated,
            "login_known": search.login_known,
        });
        match report
            .data
            .get_mut("next_run")
            .filter(|next| next.is_object())
        {
            Some(next) => next["applied"] = cost,
            None => report.data["applied"] = cost,
        }
        Ok(())
    }

    /// `watch list --applied`: marks each watched issue with `applied`
    /// (`true`, `false`, or `null` when unknown), `applied_at`, and
    /// `applied_basis`, what settled it.
    pub(crate) fn watch_applied(
        &self,
        entries: &mut Value,
        warnings: &mut Vec<String>,
        partial: &mut bool,
    ) -> Result<()> {
        let Some(rows) = entries.as_array_mut() else {
            return Ok(());
        };
        let client = self.applied_client()?;
        let login = client.login(&self.store, None, false, self.freshness, self.now)?;
        let list = client.applications(&self.store, &login, self.freshness, self.now)?;
        warnings.extend(list.warnings.iter().cloned());
        *partial |= list.partial;
        let mut references = Vec::new();
        for row in rows.iter() {
            let id = row["issue_id"].as_str().unwrap_or_default();
            references.push(self.store.cached_github_reference(id)?);
        }
        let known: Vec<_> = references.iter().flatten().cloned().collect();
        let batch = client.comments(&self.store, &login, &known, self.freshness, self.now)?;
        warnings.extend(batch.warnings);
        *partial |= batch.partial;
        let mut checks = batch.results.into_iter();
        let mut unreferenced = Vec::new();
        for (row, reference) in rows.iter_mut().zip(references) {
            // What settled the mark: the issue's comments, the search
            // alone, nothing, or no GitHub reference to look for.
            let (applied, at, basis) = match reference {
                None => {
                    unreferenced.extend(row["issue_id"].as_str().map(str::to_owned));
                    (Value::Null, None, "no_github_reference")
                }
                Some((repo, number)) => match checks.next().unwrap_or(CommentCheck::Unknown) {
                    CommentCheck::Applied(at) => (json!(true), Some(at), "comments"),
                    CommentCheck::NotApplied => (json!(false), None, "comments"),
                    CommentCheck::Unknown if list.contains(&repo, number) => {
                        (json!(true), None, "search")
                    }
                    CommentCheck::Unknown => (Value::Null, None, "unknown"),
                },
            };
            row["applied"] = applied;
            row["applied_at"] = to_json(at)?;
            row["applied_basis"] = json!(basis);
        }
        if let Some(example) = unreferenced.first() {
            *partial = true;
            warnings.push(format!(
                "{} watched issue(s) have no cached GitHub reference, so whether you applied is unknown (applied: null, applied_basis: no_github_reference); run `dwave issue show {example}` to cache the Wave issue, then list again",
                unreferenced.len()
            ));
        }
        Ok(())
    }
}

/// Point ownership is stricter than the assignment count used for limits.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum PointBucket {
    Earned,
    Assigned,
    Pending,
}

fn point_owner(
    app: &Application,
    login: &str,
    issue: &Value,
    applicant: Option<&str>,
) -> Option<bool> {
    // A Wave applicant takes precedence over possibly stale GitHub assignments.
    // Without one, require a sole GitHub assignee and no conflicting Wave mirror.
    let mine = if !issue["assignedApplicant"].is_null() {
        if !applicant.is_some_and(|name| name.eq_ignore_ascii_case(login)) {
            return None;
        }
        true
    } else {
        let mirror = issue["assignees"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if app.assignees.is_empty() && mirror.is_empty() {
            false
        } else if app.assignees.len() == 1
            && app.assigned_to(login)
            && mirror.iter().all(|user| {
                applicant_login(user).is_some_and(|name| name.eq_ignore_ascii_case(login))
            })
        {
            true
        } else {
            return None;
        }
    };
    Some(mine)
}

fn point_bucket(
    app: &Application,
    login: &str,
    issue: &Value,
    applicant: Option<&str>,
    selected: Option<&Value>,
) -> Option<PointBucket> {
    let mine = point_owner(app, login, issue, applicant)?;
    if !issue["pointsEarned"].is_null() {
        if selected.is_some_and(|wave| resolved_elsewhere(&issue["resolvedInWave"], wave)) {
            return None;
        }
        return (mine && issue["pointsEarned"].is_number()).then_some(PointBucket::Earned);
    }
    if (!mine && app.applied_at.is_none())
        || !app.state.eq_ignore_ascii_case("open")
        || cancelled(issue)
        || issue["state"]
            .as_str()
            .is_some_and(|state| state.eq_ignore_ascii_case("closed"))
        || !issue["completedAt"].is_null()
        || !matches!(issue["resolvedInWave"], Value::Null | Value::Bool(false))
        || !issue["points"].is_number()
    {
        return None;
    }
    Some(if mine {
        PointBucket::Assigned
    } else {
        PointBucket::Pending
    })
}

// Some cached records lack resolution details. Only an explicit conflict
// disqualifies an award from the selected wave.
fn resolved_elsewhere(resolved: &Value, selected: &Value) -> bool {
    let number = resolved["waveNumber"]
        .as_u64()
        .or_else(|| resolved.as_u64());
    let id = resolved["id"].as_str().filter(|id| !id.is_empty());
    number
        .zip(selected["waveNumber"].as_u64())
        .is_some_and(|(a, b)| a != b)
        || id
            .zip(selected["id"].as_str())
            .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
}

#[derive(Default, Serialize)]
struct PointTotals {
    earned: Option<Number>,
    assigned: Estimate,
    pending: Estimate,
}

#[derive(Default, Serialize)]
struct Estimate {
    points: Option<Number>,
    weighted_points: Option<u64>,
}

impl PointTotals {
    fn add(&mut self, bucket: Option<PointBucket>, issue: &Value, weighted: Option<u64>) {
        let estimate = match bucket {
            Some(PointBucket::Earned) => {
                return add_points(&mut self.earned, &issue["pointsEarned"])
            }
            Some(PointBucket::Assigned) => &mut self.assigned,
            Some(PointBucket::Pending) => &mut self.pending,
            None => return,
        };
        add_points(&mut estimate.points, &issue["points"]);
        if let Some(score) = weighted {
            let total = estimate.weighted_points.get_or_insert(0);
            *total = total.saturating_add(score);
        }
    }
}

// Keep unknown totals distinct from zero and preserve fractional awards.
fn add_points(total: &mut Option<Number>, value: &Value) {
    let Value::Number(value) = value else { return };
    let Some(previous) = total else {
        *total = Some(value.clone());
        return;
    };
    *total = match (previous.as_u64(), value.as_u64()) {
        (Some(a), Some(b)) => Some(a.saturating_add(b).into()),
        _ => Number::from_f64(previous.as_f64().unwrap() + value.as_f64().unwrap()),
    };
}

/// How the Wave issues of `dwave applied`'s rows were found.
#[derive(Default)]
struct WaveLookupCounts {
    cached: u64,
    fetched: u64,
    not_in_wave: u64,
    skipped_offline: u64,
    skipped_budget: u64,
    error: u64,
    /// A row without Wave details, for the command that fills it.
    example: Option<String>,
}

impl WaveLookupCounts {
    fn add(&mut self, how: WaveLookup, app: &Application) {
        let count = match how {
            WaveLookup::Cached => &mut self.cached,
            WaveLookup::Fetched => &mut self.fetched,
            WaveLookup::NotInWave => &mut self.not_in_wave,
            WaveLookup::SkippedOffline => &mut self.skipped_offline,
            WaveLookup::SkippedBudget => &mut self.skipped_budget,
            WaveLookup::Error => &mut self.error,
        };
        *count += 1;
        if matches!(
            how,
            WaveLookup::SkippedOffline | WaveLookup::SkippedBudget | WaveLookup::Error
        ) && self.example.is_none()
        {
            self.example = Some(format!("{}#{}", app.repo, app.number));
        }
    }

    /// `meta.applications.wave_lookup`.
    fn meta(&self) -> Value {
        json!({
            "cached": self.cached,
            "fetched": self.fetched,
            "not_in_wave": self.not_in_wave,
            "skipped_offline": self.skipped_offline,
            "skipped_budget": self.skipped_budget,
            "error": self.error,
        })
    }

    /// Why rows have no Wave details, and what fills them.
    fn warnings(&self) -> Vec<String> {
        let example = self.example.as_deref().unwrap_or("OWNER/REPO#N");
        let mut warnings = Vec::new();
        if self.skipped_offline > 0 {
            warnings.push(format!(
                "{} application(s) have no Wave ID or points (wave_lookup: skipped_offline): their Wave issues are not cached and --offline makes no requests; rerun without --offline (about 1 Wave request per repository, then cached), or run `dwave issue show {example}`",
                self.skipped_offline
            ));
        }
        if self.skipped_budget > 0 {
            warnings.push(format!(
                "{} application(s) have no Wave ID or points (wave_lookup: skipped_budget): the request budget ran out before their Wave issues were looked up; rerun, or raise --max-requests (issues found stay cached), or run `dwave issue show {example}`",
                self.skipped_budget
            ));
        }
        if self.error > 0 {
            warnings.push(format!(
                "{} application(s) have no Wave ID or points (wave_lookup: error): the Wave lookup failed (see the other warnings); rerun, or run `dwave issue show {example}`",
                self.error
            ));
        }
        warnings
    }
}

/// What a `--github` check attached to the row says about `login`'s
/// application: `Some(true)` when they are among the applicants of the
/// comments it read, `Some(false)` when every comment was read and they are
/// not, and `None` when it read none or only the most recent ones.
fn checked_applicant(issue: &Value, login: &str) -> Option<bool> {
    let applications = issue["github"].get("applications")?;
    let applicants = applications["applicants"].as_array()?;
    if applicants.iter().any(|applicant| {
        applicant
            .as_str()
            .is_some_and(|a| a.eq_ignore_ascii_case(login))
    }) {
        return Some(true);
    }
    (applications["truncated"].as_bool() != Some(true)).then_some(false)
}
