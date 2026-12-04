// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2026  Red Hat, Inc.

/// Markers delimiting the model output payload that carries the
/// final result (e.g. the patched code in synthmerge).
///
/// They are configurable so that consumers other than synthmerge
/// can use their own delimiters without touching this crate.
#[derive(Debug, Clone)]
pub struct PatchedCodeMarkers {
    pub start: String,
    pub end: String,
}

impl PatchedCodeMarkers {
    pub fn new<S: Into<String>>(start: S, end: S) -> Self {
        PatchedCodeMarkers {
            start: start.into(),
            end: end.into(),
        }
    }
}

impl Default for PatchedCodeMarkers {
    fn default() -> Self {
        PatchedCodeMarkers {
            start: "<|patched_code|>".to_string(),
            end: "<|/patched_code|>".to_string(),
        }
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
