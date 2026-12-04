// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2026  Red Hat, Inc.

/// Produce a unified diff between `base` and `remote` with
/// `patch_context_lines` context lines.
pub fn create_diff(base: &str, remote: &str, patch_context_lines: u32) -> String {
    use similar::{Algorithm, TextDiff};
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Histogram)
        .diff_lines(base, remote);
    diff.unified_diff()
        .context_radius(patch_context_lines as usize)
        .to_string()
}

// Local Variables:
// rust-format-on-save: t
// End:
