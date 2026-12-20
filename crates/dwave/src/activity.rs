//! Repository assignment activity for one explicit Wave window.

use crate::{
    args::ReposArgs,
    issue_id,
    render::{Report, View},
    to_json, usage, wave_time, App,
};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::json;
use wave_core::{
    config::validate_filter,
    engine::{Freshness, ListingOptions},
    filter::Filter,
    github::issue_reference,
};

impl App<'_> {
    pub(crate) fn activity(&mut self, program: &str, args: &ReposArgs) -> Result<Report> {
        let repo = args.repo.as_deref().context("--activity requires --repo")?;
        let selector = args.wave.context("--activity requires --wave")?;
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
        let mut skipped = 0;
        for issue in &listing.data {
            let reference = issue_reference(issue).filter(|(name, n)| {
                name.eq_ignore_ascii_case(repo)
                    && (1..=i32::MAX as u64).contains(n)
                    && issue_id(issue).is_ok()
                    && (issue["waveProgramId"].is_null()
                        || issue["waveProgramId"] == selected.program_id)
            });
            if let Some((_, n)) = reference {
                numbers.push(n);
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
        let batch = self.github()?.activity(
            &self.store,
            repo,
            &numbers,
            start..end,
            freshness,
            self.now,
        )?;
        warnings.extend(batch.warnings);
        let mut data = to_json(batch.summary)?;
        data["repo"] = json!(repo);
        data["wave_number"] = json!(number);
        data["start_date"] = json!(start);
        data["end_date"] = json!(end);
        data["listing_as_of"] = json!(listing.as_of);
        data["listed_issues"] = json!(listing.data.len());
        data["skipped_issues"] = json!(skipped);
        let mut report = Report::new(View::Activity, data, listing.as_of).program(program);
        report.meta.warnings = warnings;
        report.meta.partial = partial || batch.partial;
        Ok(report)
    }
}
