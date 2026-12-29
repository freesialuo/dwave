//! Local issue classification.

use serde_json::{json, Value};
use std::borrow::Cow;

struct Rule {
    category: &'static str,
    cues: &'static [&'static str],
    title_cues: &'static [&'static str],
    label_cues: &'static [&'static str],
}

const RULES: &[Rule] = &[
    Rule {
        category: "contract",
        cues: &[
            "soroban contract",
            "soroban contracts",
            "smart contract",
            "smart contracts",
            "contract storage",
            "contract invocation",
            "contract entrypoint",
            "on chain",
        ],
        title_cues: &[],
        label_cues: &["contract", "contracts", "soroban"],
    },
    Rule {
        category: "integration",
        cues: &[
            "stellar sdk",
            "soroban sdk",
            "wallet sdk",
            "freighter",
            "horizon api",
            "stellar rpc",
            "soroban rpc",
            "wallet integration",
            "api integration",
        ],
        title_cues: &["sdk"],
        label_cues: &["integration", "integrations", "api", "rpc", "wallet"],
    },
    Rule {
        category: "frontend",
        cues: &[
            "frontend",
            "front end",
            "user interface",
            "react component",
            "web ui",
            "ui component",
        ],
        title_cues: &["ui", "ux"],
        label_cues: &["react"],
    },
    Rule {
        category: "test",
        cues: &[
            "unit tests",
            "unit test",
            "integration tests",
            "integration test",
            "regression tests",
            "regression test",
            "end to end tests",
            "end to end test",
            "e2e tests",
            "e2e test",
            "test coverage",
        ],
        title_cues: &["tests", "testing"],
        label_cues: &["test", "qa", "e2e"],
    },
    Rule {
        category: "docs",
        cues: &[
            "readme",
            "contributing md",
            "api documentation",
            "documentation pages",
            "documentation page",
            "doc comments",
            "docstrings",
        ],
        title_cues: &["docs", "documentation", "tutorial"],
        label_cues: &[],
    },
];

/// Text of a Wave issue, including records that use the description field.
pub fn issue_description(issue: &Value) -> Option<&str> {
    ["body", "description"]
        .into_iter()
        .find_map(|key| issue[key].as_str().filter(|text| !text.trim().is_empty()))
}

/// Returns task categories and their matching cues from the issue's own labels, title and body.
///
/// Each category records up to one cue per source. Descriptions use a narrower set of cues
/// than titles and scoped labels. An issue can match several categories or fall back to
/// `unknown` when its available fields contain no recognized cues.
pub fn classify(issue: &Value) -> Value {
    let labels: Vec<_> = issue["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|label| label.as_str().or_else(|| label["name"].as_str()))
        .map(normalize)
        .collect();
    let title = normalize(issue["title"].as_str().unwrap_or_default());
    let body = normalize(&visible_body(issue_description(issue).unwrap_or_default()));

    let mut matches = Vec::new();
    for rule in RULES {
        let label = rule
            .cues
            .iter()
            .chain(rule.title_cues)
            .chain(rule.label_cues)
            .find(|cue| labels.iter().any(|label| label_matches(label, cue)));
        let title = rule
            .cues
            .iter()
            .chain(rule.title_cues)
            .find(|cue| contains_phrase(&title, cue));
        let body = rule.cues.iter().find(|cue| contains_phrase(&body, cue));
        let reasons: Vec<_> = [("label", label), ("title", title), ("body", body)]
            .into_iter()
            .filter_map(|(source, cue)| cue.map(|cue| format!("{source}: {cue}")))
            .collect();
        if !reasons.is_empty() {
            matches.push(json!({"category": rule.category, "reasons": reasons}));
        }
    }
    if matches.is_empty() {
        matches.push(json!({"category": "unknown", "reasons": ["no recognized issue signals"]}));
    }
    Value::Array(matches)
}

fn normalize(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for word in text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.extend(word.chars().map(|ch| ch.to_ascii_lowercase()));
    }
    normalized
}

fn contains_phrase(text: &str, cue: &str) -> bool {
    text.match_indices(cue).any(|(start, _)| {
        let bytes = text.as_bytes();
        (start == 0 || bytes[start - 1] == b' ')
            && matches!(bytes.get(start + cue.len()), None | Some(b' '))
    })
}

fn label_matches(label: &str, cue: &str) -> bool {
    label == cue
        || label.split_once(' ').is_some_and(|(scope, name)| {
            matches!(scope, "area" | "kind" | "type" | "scope" | "component") && name == cue
        })
}

// GitHub issue templates can contain hidden instructions mentioning unrelated tasks.
fn visible_body(mut body: &str) -> Cow<'_, str> {
    if !body.contains("<!--") {
        return Cow::Borrowed(body);
    }
    let mut visible = String::new();
    while let Some((before, comment)) = body.split_once("<!--") {
        visible.push_str(before);
        let Some((_, after)) = comment.split_once("-->") else {
            return Cow::Owned(visible);
        };
        visible.push(' ');
        body = after;
    }
    visible.push_str(body);
    Cow::Owned(visible)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_matches_words_without_confusing_integration_tests_with_sdk_work() {
        assert_eq!(
            classify(&json!({
                "labels": ["Type: TEST", {"name": "testing"}],
                "title": "Integration tests for Testnet contracts2",
                "body": "Add a regression test to catch this."
            })),
            json!([{"category": "test", "reasons": [
                "label: testing", "title: integration tests", "body: regression test"
            ]}])
        );
    }

    #[test]
    fn classify_ignores_hidden_template_text_and_recognizes_available_descriptions() {
        assert_eq!(
            classify(&json!({
                "title": "Adjust Rust configuration",
                "body": "<!-- Add unit tests and update the README. --> Recheck the format.",
                "repo": {"title": "Soroban contract documentation"}
            })),
            json!([{"category": "unknown", "reasons": ["no recognized issue signals"]}])
        );
        assert_eq!(
            classify(&json!({"body": null, "description": "Configure the Stellar RPC."})),
            json!([{"category": "integration", "reasons": ["body: stellar rpc"]}])
        );
    }
}
