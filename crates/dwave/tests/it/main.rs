//! All `dwave` integration tests, built as one test binary so the CLI and
//! its dependencies are linked once instead of once per test file.

mod activity;
mod application_cycle;
mod applied;
mod classify;
mod cli;
mod completions;
mod farms;
mod github_drift;
mod inspect;
mod links;
mod reconcile;
mod repo_health;
mod repo_resolution;
mod snapshot;
