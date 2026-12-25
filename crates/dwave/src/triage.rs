use crate::{
    render::{clean, fit, Report},
    wave_time,
};
use serde_json::Value;
use std::io::{self, Write};

fn text(value: &Value) -> String {
    clean(value.as_str().unwrap_or("unknown"))
}

pub(crate) fn human(out: &mut impl Write, report: &Report) -> io::Result<()> {
    let data = &report.data;
    let countdown = if data["ended"] == true {
        "ended".to_owned()
    } else {
        let seconds = data["seconds_remaining"].as_i64().unwrap_or_default();
        format!("{}h {}m left", seconds / 3600, seconds % 3600 / 60)
    };
    writeln!(
        out,
        "{} · Wave {} [{} to {}) · {countdown}",
        text(&data["repo"]),
        data["wave_number"],
        text(&data["start_date"]),
        text(&data["end_date"])
    )?;
    writeln!(
        out,
        "{} due soon (last 24h before Wave end) · GitHub history for {} of {} issues · Wave listing {}",
        data["due_soon"],
        data["observed_issues"],
        data["verified_issues"],
        text(&data["listing_as_of"])
    )?;
    if report.meta.partial {
        writeln!(
            out,
            "Incomplete evidence. Groups include every verified Wave issue, even without GitHub history."
        )?;
    }
    if data["excluded_issues"] != 0 {
        writeln!(out, "{} outside the selected wave", data["excluded_issues"])?;
    }
    for (group, count) in data["counts"].as_object().into_iter().flatten() {
        writeln!(out, "{group}  {count}")?;
    }
    for row in data["issues"].as_array().into_iter().flatten() {
        write!(out, "#{}  ", row["number"])?;
        let title = clean(row["title"].as_str().unwrap_or_default());
        if !title.trim().is_empty() {
            write!(out, "{} · ", fit(title.trim(), 80))?;
        }
        write!(
            out,
            "{} · applications {}",
            text(&row["group"]),
            text(&row["applications"])
        )?;
        if row["due_soon"] == true {
            write!(out, " · due soon")?;
        }
        // Completion can belong to a later wave than the selected one.
        if let Some(number) = row["resolved_wave_number"]
            .as_u64()
            .filter(|number| data["wave_number"] != *number)
        {
            write!(out, " · resolved in Wave {number}")?;
        }
        if wave_time(&row["completed_at"])
            .zip(wave_time(&data["end_date"]))
            .is_some_and(|(at, end)| at >= end)
        {
            write!(out, " · completed {}", text(&row["completed_at"]))?;
        }
        for flag in ["carryover", "revoked", "reassigned"] {
            if row[flag] == true {
                write!(out, " · {flag}")?;
            }
        }
        if let Some(first) = row["first_application_at"].as_str() {
            write!(out, " · first visible {first}")?;
        }
        if let Some(seconds) = row["wait_seconds"].as_i64() {
            write!(
                out,
                " · waited {}h {}m",
                seconds / 3600,
                seconds % 3600 / 60
            )?;
        }
        writeln!(
            out,
            "\n  {} · {}",
            text(&row["github_url"]),
            text(&row["wave_url"])
        )?;
        writeln!(
            out,
            "  GitHub {} as of {} · Wave {} · links {} · timeline {} · comments {}",
            text(&row["github_state"]),
            text(&row["observed_at"]),
            text(&row["wave_state"]),
            coverage(row, "links_complete"),
            coverage(row, "timeline_complete"),
            coverage(row, "comments_complete")
        )?;
        for pr in row["prs"].as_array().into_iter().flatten() {
            write!(out, "  {} {}", text(&pr["url"]), text(&pr["state"]))?;
            if let Some(review) = pr["review"].as_str() {
                write!(out, " · review {}", clean(review))?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn coverage(row: &Value, key: &str) -> &'static str {
    if row[key] == true {
        "complete"
    } else {
        "incomplete"
    }
}
