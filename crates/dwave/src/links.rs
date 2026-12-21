use serde_json::Value;
use wave_core::{config::validate_slug, engine::IssueReference};

pub(crate) fn attach_wave_links(issue: &mut Value, program_slug: &str, program_id: Option<&str>) {
    let Some(row) = issue.as_object_mut() else {
        return;
    };
    row.remove("wave_url");
    row.remove("apply_url");

    let Some(program_id) = program_id.filter(|id| !id.trim().is_empty()) else {
        return;
    };
    if validate_slug(program_slug).is_err()
        || row.get("waveProgramId").and_then(Value::as_str) != Some(program_id)
    {
        return;
    }
    let Some(id) = row
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| *id == id.trim())
    else {
        return;
    };
    if let Ok(IssueReference::Id(uuid)) = IssueReference::parse(id) {
        let slug = program_slug.to_ascii_lowercase();
        let url = format!("https://www.drips.network/wave/{slug}/issues/{uuid}");
        row.insert("apply_url".into(), Value::String(format!("{url}/apply")));
        row.insert("wave_url".into(), Value::String(url));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invalid_path_segments_and_unproven_membership_remove_incoming_links() {
        let id = "a20c6508-701d-44b4-af3b-8f2055cd58de";
        let spaced_id = format!(" {id}");
        for (slug, issue_id, program_id) in [
            ("a/../b", id, Some("program")),
            ("test", spaced_id.as_str(), Some("program")),
            ("test", "org/project#2", Some("program")),
            ("test", id, Some("other")),
            ("test", id, None),
        ] {
            let mut issue = json!({
                "id": issue_id,
                "waveProgramId": "program",
                "wave_url": "https://example.com/untrusted",
                "apply_url": "https://example.com/untrusted/apply",
            });
            attach_wave_links(&mut issue, slug, program_id);
            assert!(issue.get("wave_url").is_none());
            assert!(issue.get("apply_url").is_none());
        }
    }
}
