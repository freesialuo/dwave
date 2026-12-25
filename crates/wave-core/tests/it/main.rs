//! All `wave-core` integration tests, built as one test binary so the
//! library and its dependencies are linked once instead of once per test file.

mod engine_cache;
mod github_lookup;
mod http_source;
mod models;
mod no_pr_upgrade;
mod pr_filters;
mod recovery;
mod repo_resolution;
mod sync_budget;
