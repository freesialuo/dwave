//! `dwave repos --health` and `dwave repos --sort merge-speed`: the
//! repository listing with GitHub merge health on each record.
//!
//! Health is looked up only for a bounded set of repositories, never the
//! whole catalogue: the requested page for `--health`, and the top
//! `--candidates` repositories of the `--candidates-by` order for
//! `--sort merge-speed`, which are ranked and then paged.

use crate::args::{RepoSortArg, ReposArgs};
use crate::render::{Page, Report, View};
use crate::{usage, App};
use anyhow::{anyhow, Result};
use clap::ValueEnum;
use serde_json::Value;
use std::sync::Arc;
use wave_core::{
    config::parse_duration,
    engine::RepoOptions,
    health::{record_names, sort_by_merge_speed, Candidates, HealthClient, BATCH_SIZE},
};

impl App<'_> {
    pub(crate) fn repos_with_health(&mut self, program: &str, args: &ReposArgs) -> Result<Report> {
        let merge_speed = matches!(args.sort, Some(RepoSortArg::MergeSpeed));
        if !merge_speed && (args.candidates.is_some() || args.candidates_by.is_some()) {
            return Err(usage(anyhow!(
                "--candidates and --candidates-by only apply to --sort merge-speed"
            )));
        }
        if matches!(args.candidates_by, Some(RepoSortArg::MergeSpeed)) {
            return Err(usage(anyhow!(
                "--candidates-by takes issues, stars, forks, available, or weighted"
            )));
        }
        let candidates = args.candidates.unwrap_or(ReposArgs::DEFAULT_CANDIDATES);
        let (sort, limit, page) = if merge_speed {
            (args.candidates_by.map(Into::into), candidates, 1)
        } else {
            (args.sort.map(Into::into), args.limit, args.page)
        };
        let options = RepoOptions {
            freshness: self.freshness,
            search: args.search.clone(),
            languages: args.languages.clone(),
            sort,
            limit,
            page,
            hide_farms: args.hide_farms,
        };
        let listing = self.engine().ranked_repos(program, &options)?;
        let mut data = listing.data;

        let batch = self.health_client()?.health(
            &self.store,
            &record_names(&data),
            self.freshness,
            self.now,
        )?;
        batch.annotate(&mut data, self.now);
        let mut warnings = listing.warnings;
        warnings.extend(batch.warnings);
        let mut check = batch.check;

        let (rows, page) = if merge_speed {
            sort_by_merge_speed(&mut data);
            let ranked = data.len() as u64;
            let order = match args.candidates_by {
                Some(order) => order
                    .to_possible_value()
                    .map_or_else(String::new, |value| value.get_name().to_owned()),
                None if args.search.as_deref().is_some_and(|s| !s.trim().is_empty()) => {
                    "name_match".to_owned()
                }
                None => "issues".to_owned(),
            };
            if listing.total > ranked {
                warnings.push(format!(
                    "merge-speed ranked only the first {ranked} of {} matching repositories in {} order; narrow with --search or --language, or raise --candidates (up to 100, 1 GitHub request per {BATCH_SIZE} uncached repositories)",
                    listing.total,
                    order.replace('_', " ")
                ));
            }
            check.candidates = Some(Candidates {
                order,
                limit: u64::from(candidates),
                ranked,
                matching: listing.total,
            });
            let offset = usize::try_from(u64::from(args.page - 1) * u64::from(args.limit))
                .unwrap_or(usize::MAX);
            let rows: Vec<Value> = data
                .into_iter()
                .skip(offset)
                .take(args.limit as usize)
                .collect();
            let mut page = Page::new(args.page, args.limit, ranked);
            // The candidates are all there unless the catalogue ran short.
            page.total_exact = listing.total_exact || ranked >= u64::from(candidates);
            (rows, page)
        } else {
            let mut page = Page::new(args.page, args.limit, listing.total);
            page.total_exact = listing.total_exact;
            (data, page)
        };
        let mut report = Report::new(
            View::ReposHealth { now: self.now },
            Value::Array(rows),
            listing.as_of,
        )
        .program(program);
        report.page = Some(page);
        report.meta.partial = listing.partial || batch.partial;
        report.meta.warnings = warnings;
        report.meta.health_check = Some(check);
        Ok(report)
    }

    fn health_client(&self) -> Result<HealthClient> {
        let gateway = Arc::clone(&self.gateway);
        let ttl = parse_duration(&self.config.health_ttl)?;
        Ok(match &self.github_token {
            Some(token) => HealthClient::with_token(gateway, ttl, token.clone()),
            None => HealthClient::new(gateway, ttl),
        })
    }
}
