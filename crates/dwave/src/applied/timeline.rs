//! The application search limits the scope. Assignment history comes only
//! from GitHub, so this view needs no per-issue Wave lookup.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use wave_core::{
    applied::{cached_comment_check, AppliedList, CommentCheck, Window},
    engine::Freshness,
};

use crate::{
    render::{Report, View},
    to_json, App,
};

impl App<'_> {
    pub(super) fn timeline(
        &self,
        wave: &Value,
        window: Window,
        list: &AppliedList,
        freshness: Freshness,
    ) -> Result<Report> {
        let end = window.until.context("the wave has no valid end date")?;
        ensure!(window.since < end, "the wave must end after it starts");
        // The batched history already reads comments. A cached direct check
        // can also date an application when the history is inaccessible or
        // truncated. An early application does not rule out a later one.
        let mut repos = BTreeMap::<String, BTreeMap<u64, _>>::new();
        for app in &list.applications {
            let cached = cached_comment_check(&self.store, &list.login, &app.repo, app.number)?;
            let date = match cached {
                Some((CommentCheck::Applied(at), _))
                    if at >= end && freshness != Freshness::Fresh =>
                {
                    continue
                }
                Some((CommentCheck::Applied(at), _)) if (window.since..end).contains(&at) => {
                    Some(at)
                }
                _ if app.updated_at.is_some_and(|at| at < window.since) => continue,
                _ => None,
            };
            repos
                .entry(app.repo.to_ascii_lowercase())
                .or_default()
                .insert(app.number, (app, date));
        }

        let github = self.github()?;
        let mut report = Report::new(View::ApplicationTimeline, Value::Null, list.as_of);
        if self.now >= end && list.as_of.is_some_and(|at| at < end) {
            report.meta.partial = true;
            report.meta.warnings.push(
                "The application search predates wave end and may omit later applications. Refresh with --fresh".into(),
            );
        }
        let mut rows = Vec::new();
        let mut undated = Vec::new();
        for (repo, issues) in repos {
            let numbers = issues.keys().copied().collect::<Vec<_>>();
            let batch = github.application_timeline(
                &self.store,
                (&repo, &numbers),
                window.since..end,
                &list.login,
                freshness,
                self.now,
            )?;
            report.meta.partial |= batch.partial;
            report.meta.warnings.extend(batch.warnings);
            for mut history in batch.rows {
                let (app, cached) = issues[&history.number];
                // A complete page cannot rule out a comment posted after the read.
                if cached
                    .zip(history.observed_at)
                    .is_some_and(|(at, read)| at > read)
                {
                    history.applications_complete = false;
                    history.partial = true;
                    report.meta.partial = true;
                    report.meta.warnings.push(format!(
                        "GitHub history for {repo}#{} predates the confirmed application. Refresh with --fresh",
                        history.number
                    ));
                }
                let visible = history
                    .applications
                    .iter()
                    .find(|entry| entry.login.eq_ignore_ascii_case(&list.login));
                // A search hit alone cannot place an application in this wave.
                let Some(at) = visible
                    .map(|entry| entry.at)
                    .into_iter()
                    .chain(cached.filter(|_| !history.applications_complete))
                    .min()
                else {
                    if !history.applications_complete {
                        undated.push(format!("{repo}#{}", history.number));
                    }
                    continue;
                };
                let mut row = to_json(history)?;
                row["applied_at"] = json!(at);
                if row["current_assignees"].is_null() && list.assignees_verified(app) {
                    row["current_assignees"] = json!(app.assignees);
                    row["current_assignees_at"] = json!(list.as_of);
                } else {
                    row["current_assignees_at"] = if row["current_assignees"].is_null() {
                        Value::Null
                    } else {
                        row["observed_at"].clone()
                    };
                }
                rows.push(row);
            }
        }
        if !undated.is_empty() {
            report.meta.partial = true;
            report.meta.warnings.push(format!(
                "No application could be dated in this wave for {}. These search hits were omitted",
                undated.join(", ")
            ));
        }
        report.meta.applications = Some(json!({
            "login": list.login, "wave_number": wave["waveNumber"], "window": window,
            "applications": rows.len(),
        }));
        report.data = Value::Array(rows);
        Ok(report)
    }
}
