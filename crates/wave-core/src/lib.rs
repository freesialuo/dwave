//! Synchronous, read-only client and local SQLite cache for Drips Wave.
//!
//! `wave-core` powers the `dwave` CLI with:
//! - [`source::HttpWaveSource`] and [`gateway::Gateway`] for rate-limited, budgeted, retry-safe Wave GET requests,
//! - [`store::Store`] and [`engine::Engine`] for TTL-aware caching, query planning, and resumable scoped syncs,
//! - [`watch::Watcher`] for on-demand watchlist snapshots and change detection,
//! - [`rollup::group_by_repo`] for local per-repository rollups of a whole matching set,
//! - [`health::HealthClient`] for repository merge health (merge speed, outside authors, closed-unmerged share) from batched GitHub GraphQL queries, cached per repository,
//! - [`github::GitHubClient`] for cross-checking issues with GitHub: batched GraphQL status checks cached per issue, with a conditional (`ETag`/`304`) REST fallback when no token is available, and
//! - tolerant typed projections ([`Issue`], [`IssueState`], [`Program`], [`Repo`], [`Wave`], [`WaveStatus`]) that preserve unrecognized fields in `extra`.

pub mod applications;
pub mod applied;
pub mod classify;
pub mod config;
pub mod drift;
pub mod engine;
pub mod farm;
pub mod filter;
pub mod gateway;
pub mod github;
pub mod health;
pub mod inspect;
pub mod models;
pub mod repos;
pub mod rollup;
pub mod source;
pub mod store;
pub mod watch;

pub use models::{Issue, IssueState, Program, Repo, Wave, WaveStatus};
