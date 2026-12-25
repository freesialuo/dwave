//! Render the pinned remote evidence alongside a fresh, optional local check.
mod probe;

use crate::{render::clean, report_for, usage, App, Report, View};
use std::io::{self, Write};
use wave_core::inspect::Inspection;

impl App<'_> {
    pub(crate) fn inspect(&self, repo: &str, local: bool) -> anyhow::Result<Report> {
        Inspection::validate_repo(repo).map_err(usage)?;
        let snapshot = self
            .github()?
            .inspect(&self.store, repo, self.freshness, self.now)?;
        let checks = probe::check(&snapshot.data.analysis.requirements, local);
        let mut report = report_for(View::Inspect, snapshot)?;
        report.data["checks"] = serde_json::to_value(checks)?;
        Ok(report)
    }
}

pub(crate) fn human(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let data = &report.data;
    let text = |value: &serde_json::Value| clean(value.as_str().unwrap_or("unknown"));
    writeln!(out, "{} · {}", text(&data["repo"]), text(&data["status"]))?;
    if data["status"] != "inspected" {
        return Ok(());
    }
    writeln!(out, "{} @ {}", text(&data["branch"]), text(&data["commit"]))?;
    let paths = data["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(text)
        .collect::<Vec<_>>();
    writeln!(
        out,
        "{} of {} matching files{}: {}",
        paths.len(),
        data["matched_files"],
        if data["truncated"] == true {
            " (truncated)"
        } else {
            ""
        },
        paths.join(", ")
    )?;
    writeln!(out, "Evidence (unlisted technologies are unknown)")?;
    for item in data["evidence"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  {} · {} = {}  [{}]",
            text(&item["kind"]),
            text(&item["name"]),
            text(&item["value"]),
            text(&item["path"])
        )?;
    }
    writeln!(out, "Local requirements (--local checks installed tools)")?;
    if data["checks"].as_array().is_none_or(Vec::is_empty) {
        writeln!(out, "  Unknown")?;
    }
    for item in data["checks"].as_array().into_iter().flatten() {
        let requirement = item["version"]
            .as_str()
            .map(|v| format!(" {}", clean(v)))
            .unwrap_or_default();
        let installed = item["installed"]
            .as_str()
            .map(|v| format!(" ({})", clean(v)))
            .unwrap_or_default();
        writeln!(
            out,
            "  {}{} · {}{}  [{}]",
            text(&item["tool"]),
            requirement,
            text(&item["status"]),
            installed,
            text(&item["path"])
        )?;
    }
    Ok(())
}
