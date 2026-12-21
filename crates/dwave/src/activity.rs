//! Repository assignment activity for one explicit Wave window.

use crate::{
    args::ReposArgs,
    issue_id,
    links::attach_wave_links,
    render::{Report, View},
    to_json, usage, wave_time, App,
};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::json;
use std::collections::BTreeMap;
use wave_core::{
    config::validate_filter,
    engine::{Freshness, ListingOptions},
    filter::Filter,
    github::issue_reference,
};

impl App<'_> {
    pub(crate) fn activity(&mut self, program: &str, args: &ReposArgs) -> Result<Report> {
        let repo = args
            .repo
            .as_deref()
            .context("repository report requires --repo")?;
        let selector = args.wave.context("repository report requires --wave")?;
        let filter = Filter {
            state: None,
            repos: vec![repo.to_owned()],
            ..Filter::default()
        };
        validate_filter(&filter).map_err(usage)?;
        if repo.split('/').any(|part| matches!(part, "." | "..")) {
            return Err(usage(anyhow!(
                "invalid repository {repo:?}; expected OWNER/REPO"
            )));
        }
        let mut partial = false;
        let mut warnings = Vec::new();
        let selected = self.selected_wave(program, selector, true, &mut warnings, &mut partial)?;
        let wave = &selected.wave;
        let number = wave["waveNumber"]
            .as_u64()
            .context("the wave has no number")?;
        let start = wave_time(&wave["startDate"]).context("the wave has no valid start date")?;
        let end = wave_time(&wave["endDate"]).context("the wave has no valid end date")?;
        ensure!(start < end, "the wave must end after it starts");
        if start > self.now {
            return Err(usage(anyhow!("wave {number} has not started yet")));
        }

        // A failed forced schedule refresh must not combine an old wave
        // selection with new observations. Include closed issues too: an
        // assignment can precede a close or a removal from the assignee list.
        let freshness = if selected.fallback.is_some() {
            Freshness::Offline
        } else {
            self.freshness
        };
        let options = ListingOptions {
            freshness,
            all: true,
            ..ListingOptions::default()
        };
        let listing =
            self.engine()
                .list_for_program(program, selected.resolved, &filter, options)?;
        warnings.extend(listing.warnings);
        partial |= listing.partial || !listing.total_exact;
        // The wave can end before the listing's TTL expires. Even complete
        // GitHub histories cannot account for issues added in the final gap.
        if self.now >= end && listing.as_of.is_some_and(|at| at < end) {
            partial = true;
            warnings.push(
                "the cached issue listing predates the end of this wave; run again with --fresh"
                    .into(),
            );
        } else if listing.as_of.is_some_and(|at| at < start) {
            partial = true;
            warnings
                .push("the cached issue listing predates this wave; run again with --fresh".into());
        }
        if freshness == Freshness::Offline
            && Freshness::Default.allows_fetch(
                listing.as_of,
                self.engine_config.listing_ttl,
                self.now,
            )
        {
            partial = true;
        }

        // Wave can omit the program field on a program-scoped response.
        // Never follow a conflicting identity. The GitHub client deduplicates
        // issue numbers and expects a positive GraphQL Int.
        let mut numbers = Vec::new();
        let mut issues = BTreeMap::new();
        let listed = listing.data.len();
        let mut skipped = 0;
        let mut excluded = 0;
        for mut issue in listing.data {
            // An all-state listing spans multiple waves. Keep carryovers
            // and undated records unless Wave proves they were out of scope.
            if args.triage {
                let resolved = &issue["resolvedInWave"];
                let settled = resolved["waveNumber"]
                    .as_u64()
                    .or_else(|| resolved.as_u64());
                if wave_time(&issue["createdAt"]).is_some_and(|at| at >= end)
                    || wave_time(&issue["completedAt"]).is_some_and(|at| at < start)
                    || settled.is_some_and(|n| n > 0 && n < number)
                {
                    excluded += 1;
                    continue;
                }
            }
            let reference = issue_reference(&issue).filter(|(name, n)| {
                name.eq_ignore_ascii_case(repo)
                    && (1..=i32::MAX as u64).contains(n)
                    && issue_id(&issue).is_ok()
                    && (issue["waveProgramId"].is_null()
                        || issue["waveProgramId"] == selected.program_id)
            });
            if let Some((_, n)) = reference {
                if args.triage {
                    attach_wave_links(&mut issue, program, Some(&selected.program_id));
                    if let std::collections::btree_map::Entry::Vacant(entry) = issues.entry(n) {
                        entry.insert(issue);
                    } else {
                        partial = true;
                        warnings.push(format!(
                            "multiple Wave records for {repo}#{n}; showing the first only"
                        ));
                    }
                } else {
                    numbers.push(n);
                }
            } else {
                skipped += 1;
            }
        }
        if skipped > 0 {
            partial = true;
            warnings.push(format!(
                "skipped {skipped} Wave issue(s) without a verified GitHub reference for {repo}"
            ));
        }
        let client = self.github()?;
        let (batch, view, mut data) = if args.triage {
            let mut result =
                client.triage(&self.store, repo, &issues, start..end, freshness, self.now)?;
            result.data["excluded_issues"] = json!(excluded);
            for row in result.data["issues"].as_array_mut().into_iter().flatten() {
                if let Some(issue) = row["number"].as_u64().and_then(|n| issues.get(&n)) {
                    row["wave_url"] = issue["wave_url"].clone();
                }
            }
            (result.activity, View::Triage, result.data)
        } else {
            let activity =
                client.activity(&self.store, repo, &numbers, start..end, freshness, self.now)?;
            (activity, View::Activity, json!({}))
        };
        warnings.extend(batch.warnings);
        if let Some(summary) = to_json(batch.summary)?.as_object() {
            for (key, value) in summary {
                data[key] = value.clone();
            }
        }
        data["repo"] = json!(repo);
        data["wave_number"] = json!(number);
        data["start_date"] = json!(start);
        data["end_date"] = json!(end);
        data["listing_as_of"] = json!(listing.as_of);
        data["listed_issues"] = json!(listed);
        data["skipped_issues"] = json!(skipped);
        let mut report = Report::new(view, data, listing.as_of).program(program);
        report.meta.warnings = warnings;
        report.meta.partial = partial || batch.partial;
        Ok(report)
    }
}
