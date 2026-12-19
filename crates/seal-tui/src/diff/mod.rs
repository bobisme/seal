//! Unified diff parser and rendering

mod parse;

pub use parse::{DiffHunk, DiffLine, DiffLineKind, ParsedDiff, hunk_exclusion_ranges};
