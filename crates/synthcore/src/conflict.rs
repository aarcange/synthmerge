// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2026  Red Hat, Inc.

use crate::hunk::Hunk;
use anyhow::Result;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum CommitType {
    Clean,
    CleanDisabled,
    ConflictAndClean,
    #[default]
    Conflict,
}

impl CommitType {
    pub fn is_clean(&self) -> bool {
        matches!(self, CommitType::Clean | CommitType::CleanDisabled)
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, CommitType::Conflict | CommitType::ConflictAndClean)
    }
}

impl std::ops::Add for CommitType {
    type Output = Result<Self>;

    fn add(self, other: Self) -> Self::Output {
        use CommitType::*;
        match (self, other) {
            (Clean, Clean) => Ok(Clean),
            (Conflict, Conflict) => Ok(Conflict),
            (CleanDisabled, CleanDisabled) => Ok(CleanDisabled),
            (Clean, CleanDisabled) => Ok(Clean),
            (CleanDisabled, Clean) => Ok(Clean),
            (_, _) => Ok(ConflictAndClean),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Conflict {
    pub file_path: String,
    pub conflict_code: String,
    pub head_context: String,
    pub tail_context: String,
    pub conflict_patch: String,
    pub conflict_raw_patch: Option<String>,
    pub start_line: usize,
    pub nr_conflict_lines: usize,
    pub local_start: usize,
    pub local_end: usize,
    pub new_local_start: usize,
    pub new_local_end: usize,
    pub base_start: usize,
    pub base_end: usize,
    pub remote_start: usize,
    pub remote_end: usize,
    pub nr_head_context_lines: usize,
    pub nr_tail_context_lines: usize,
    pub marker_size: usize,
    pub commit_type: CommitType,
    pub merged_local_lines: Arc<Vec<String>>,
    pub code_snippets: Arc<Vec<Snippet>>,
    pub hunks: Vec<Hunk>,
    pub conflict_relocation: bool,
    /// Lowest calc_distances value found by previous relocation
    /// passes: any relocation candidate with a distance greater or
    /// equal to this value is ignored in the next passes, so the
    /// relocation can't ping-pong between two positions forever.
    pub relocation_distance: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedConflict {
    pub conflict: Conflict,
    pub resolved_version: String,
    pub model: String,
    pub duration: f64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub logprob: Option<f64>,
    pub deduplicated_conflicts: Vec<ResolvedConflict>,
    pub endpoint_index: usize,
    pub multi: Option<usize>,
    pub beam: Option<usize>,
    pub no_change: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snippet {
    pub snippet: String,
    pub local_start: usize,
    pub local_end: usize,
}

// Local Variables:
// rust-format-on-save: t
// End:
