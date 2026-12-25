//! Bounded public-repository evidence, independent of the local machine.
use serde::{Deserialize, Serialize};

mod nesting;
pub mod stack;

/// One default-branch snapshot. All paths and findings refer to the same commit.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Inspection {
    pub repo: String,
    pub status: String,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub matched_files: usize,
    pub files: Vec<String>,
    pub truncated: bool,
    #[serde(flatten)]
    pub analysis: stack::Analysis,
}
