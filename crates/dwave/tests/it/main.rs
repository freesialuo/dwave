//! All `dwave` integration tests, built as one test binary so the CLI and
//! its dependencies are linked once instead of once per test file.

mod activity;
mod application_cycle;
mod applied;
mod cli;
mod farms;
mod github_drift;
mod links;
mod reconcile;
mod repo_health;
mod repo_resolution;
