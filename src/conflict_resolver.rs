// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2025-2026  Red Hat, Inc.

use crate::context;
use anyhow::Result;
use futures::future::select_all;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use synthcore::conflict::{CommitType, Conflict, ResolvedConflict};
use synthcore::diff::create_diff;
use synthcore::git_utils::ResolutionMode;
use synthllm::api_client::{
    ApiClient, ApiRequest, ApiResponse, ApiResponseEntry, Message, MessageRole, RequestPayload,
};
use synthllm::config::{Config, EndpointConfig, EndpointTypeConfig};
use synthllm::lmdb_cache::{ApiCache, LmdbCacheImpl};
use synthllm::markers::PatchedCodeMarkers;
use synthllm::prob;

/// Format-retry counters of a single model: how many retries were
/// issued because its answer could not be used, and how many of them
/// produced a usable answer.
#[derive(Debug)]
pub struct ModelAttempts {
    pub retries: usize,
    pub parsed_retries: usize,
}

/// The outcome of a query of an endpoint chain: the response of every
/// variant, the fallback that answered (if any) and the variants that
/// were retried because their answer could not be used.
struct QueryOutcome {
    response: ApiResponse,
    fallback: Option<usize>,
    /// The index of every retried variant, with whether the retry
    /// produced a parseable answer.
    retried: Vec<(usize, bool)>,
}

/// Why a variant needs a format retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryReason {
    /// No entry contains a PATCHED CODE block.
    ParseFailure,
    /// At least one entry contains a PATCHED CODE block, but every
    /// parseable one looks like a patch rather than code.
    PatchLike,
}

/// Per-class outcome of a conflict, used to decide whether the file
/// may be retried with a larger context instead of settling for the
/// other class' solutions.
///
/// This is not about the format retry: it tracks whether the models
/// answered at all. When none of the primary models produced a usable
/// answer and the failure is recoverable (e.g. the model returned the
/// code unchanged because the input selected by patch_locator or git
/// pointed at the wrong location), the solutions of the non-primary
/// models are discarded so the file can be retried with an enlarged
/// context.
#[derive(Debug, Clone, Copy)]
struct ClassStatus {
    /// No beam-0/multi-0 solution from this class yet.
    no_solutions: bool,
    /// A failure that may succeed with a larger context was seen.
    recoverable: bool,
}

impl ClassStatus {
    fn new() -> Self {
        Self {
            no_solutions: true,
            recoverable: false,
        }
    }
}

impl RetryReason {
    fn description(self) -> &'static str {
        match self {
            RetryReason::ParseFailure => "parse failure",
            RetryReason::PatchLike => "patch-like output",
        }
    }
}

#[derive(Debug)]
pub struct ResolverErrors {
    pub errors: HashMap<String, usize>,
    pub retry_files: HashSet<String>,
    pub model_attempts: HashMap<String, ModelAttempts>,
}

pub struct ConflictResolver<'a> {
    config: &'a Config,
    git_diff: Option<String>,
    bench: bool,
    start_regex: Arc<Regex>,
    end_regex: Arc<Regex>,
    reject_no_change: bool,
    lmdb_cache: Option<Arc<LmdbCacheImpl>>,
    /// Whether the endpoints may fall back to their `fallbacks` list,
    /// see `ApiClient::with_fallbacks`.
    fallbacks: bool,
    resolution_mode: ResolutionMode,
}

impl<'a> ConflictResolver<'a> {
    const FENCE: &'static str = "```";
    const DIFF_START: &'static str = "<|diff|>";
    const DIFF_END: &'static str = "<|/diff|>";
    const PATCH_START: &'static str = "<|patch|>";
    const PATCH_END: &'static str = "<|/patch|>";
    const CODE_START: &'static str = "<|code|>";
    const CODE_END: &'static str = "<|/code|>";
    const CODE_SNIPPETS_START: &'static str = "<|code_snippets|>";
    const CODE_SNIPPETS_END: &'static str = "<|/code_snippets|>";
    const CODE_SNIPPET_START: &'static str = "<|code_snippet|>";
    const CODE_SNIPPET_END: &'static str = "<|/code_snippet|>";
    const PATCHED_CODE_START: &'static str = "<|patched_code|>";
    const PATCHED_CODE_END: &'static str = "<|/patched_code|>";
    const REGEXP_PATCHED_CODE_START: &'static str =
        r"(?ms)^(?:```)?(?:[{<|]{1,3}|< \|)patched_code[|>}]{1,3}$\n";
    const REGEXP_PATCHED_CODE_END: &'static str =
        r"(?ms)^(?:[{<|/]{1,4}|< \|/)patched_code[|>}]{1,3}(?:```)?$";

    pub fn patched_code_markers() -> PatchedCodeMarkers {
        PatchedCodeMarkers::new(Self::PATCHED_CODE_START, Self::PATCHED_CODE_END)
    }

    fn start_regex() -> Regex {
        Regex::new(Self::REGEXP_PATCHED_CODE_START).unwrap()
    }

    fn end_regex() -> Regex {
        Regex::new(Self::REGEXP_PATCHED_CODE_END).unwrap()
    }

    pub fn new(
        config: &'a Config,
        git_diff: Option<String>,
        bench: bool,
        cache_path: Option<String>,
        cache_overwrite: bool,
        reject_no_change: bool,
        resolution_mode: ResolutionMode,
    ) -> Self {
        let mut lmdb_cache: Option<Arc<LmdbCacheImpl>> = None;
        if let Some(ref path) = cache_path {
            lmdb_cache = Some(Arc::new(
                ApiCache::create_from_path(path, cache_overwrite)
                    .expect("Failed to create API cache"),
            ));
        }
        ConflictResolver {
            config,
            git_diff,
            bench,
            start_regex: Arc::new(Self::start_regex()),
            end_regex: Arc::new(Self::end_regex()),
            reject_no_change,
            lmdb_cache,
            fallbacks: true,
            resolution_mode,
        }
    }

    /// Enable or disable the fallback endpoints at runtime, see
    /// `ApiClient::with_fallbacks`. The benchmark disables them so that
    /// every result is attributed to the model that actually produced
    /// it, even when the configuration declares fallbacks.
    ///
    /// The binary does not call it: the resolver is only built by
    /// `main` (fallbacks enabled) and by the benchmark (disabled).
    #[allow(dead_code)]
    pub(crate) fn with_fallbacks(mut self, fallbacks: bool) -> Self {
        self.fallbacks = fallbacks;
        self
    }

    /// Resolve all conflicts using AI
    pub async fn resolve_conflicts(
        self,
        conflicts: &BTreeMap<String, Vec<Conflict>>,
        prev_resolved_conflicts: &[ResolvedConflict],
    ) -> Result<(Vec<ResolvedConflict>, ResolverErrors)> {
        let config = &self.config;
        let endpoints = config.get_all_endpoints();
        // The training example is a constant string: build it once per
        // run instead of once per endpoint per conflict.
        let training = Self::create_training();
        let mut resolved_conflicts = Vec::new();
        let mut resolver_errors = ResolverErrors {
            errors: HashMap::new(),
            retry_files: HashSet::new(),
            model_attempts: HashMap::new(),
        };

        let nr_conflicts: usize = conflicts.values().map(|c| c.len()).sum();
        // Index previous resolved conflicts by (file_path, local_start,
        // local_end) to avoid scanning the whole list for every
        // conflict.
        let mut prev_by_key: HashMap<(&str, usize, usize), Vec<&ResolvedConflict>> =
            HashMap::with_capacity(prev_resolved_conflicts.len());
        for prev_conflict in prev_resolved_conflicts {
            prev_by_key
                .entry((
                    prev_conflict.conflict.file_path.as_str(),
                    prev_conflict.conflict.local_start,
                    prev_conflict.conflict.local_end,
                ))
                .or_default()
                .push(prev_conflict);
        }
        for (conflict_index, conflict) in conflicts.values().flatten().enumerate() {
            // Check if we have a previous resolved conflict that matches this one
            if let Some(prev_matches) = prev_by_key.get(&(
                conflict.file_path.as_str(),
                conflict.local_start,
                conflict.local_end,
            )) {
                for prev_conflict in prev_matches {
                    resolved_conflicts.push((*prev_conflict).clone());
                }
                let conflict_info = format!(
                    "Skipping resolved conflict {} of {} in {}:{}->{}",
                    conflict_index + 1,
                    nr_conflicts,
                    conflict.file_path,
                    conflict.start_line,
                    conflict.local_start
                );
                log::info!("{}", conflict_info);
                continue;
            }
            if !self.bench {
                let conflict_info = format!(
                    "Resolving conflict {} of {} in {}:{}->{}",
                    conflict_index + 1,
                    nr_conflicts,
                    conflict.file_path,
                    conflict.start_line,
                    conflict.local_start
                );
                println!("{}", conflict_info);
                log::info!("{}", conflict_info);
            }

            // Create the prompt for AI resolution
            let prompt = self.create_prompt(conflict);
            let patch = conflict.conflict_patch.clone();
            let code = format!(
                "{}{}{}",
                conflict.head_context, conflict.conflict_code, conflict.tail_context
            );
            // Format the diff once per conflict instead of once per
            // endpoint: it can be up to max_context_size bytes.
            let git_diff = self.create_git_diff(conflict);

            // Try to resolve with all endpoints in parallel
            let mut futures = Vec::new();
            for (endpoint_index, endpoint) in endpoints.iter().enumerate() {
                if conflict.commit_type == CommitType::Clean && !endpoint.primary {
                    continue;
                }
                let client = ApiClient::new(
                    endpoint.clone(),
                    self.lmdb_cache.clone(),
                    Self::patched_code_markers(),
                )
                .with_user_agent(concat!(
                    env!("CARGO_PKG_NAME"),
                    "/",
                    env!("CARGO_PKG_VERSION")
                ))
                .with_fallbacks(self.fallbacks);
                let api_request = Self::endpoint_request(
                    endpoint,
                    &prompt,
                    &patch,
                    &code,
                    git_diff.as_deref(),
                    &training,
                )?;
                let endpoint = endpoint.clone();
                let start_regex = self.start_regex.clone();
                let end_regex = self.end_regex.clone();
                let conflict = conflict.clone();
                let handle = tokio::spawn(async move {
                    let result = Self::query_with_retry(
                        &client,
                        &api_request,
                        &endpoint,
                        &conflict,
                        &start_regex,
                        &end_regex,
                    )
                    .await;
                    (result, endpoint_index)
                });
                futures.push(handle);
            }

            let mut results = Vec::new();
            while !futures.is_empty() {
                let (result, _, remaining) = select_all(futures).await;
                futures = remaining;
                match result {
                    Ok((result, endpoint_index)) => {
                        let (result, fallback, retried) = match result {
                            Ok(outcome) => {
                                (Ok(outcome.response), outcome.fallback, outcome.retried)
                            }
                            Err(e) => (Err(e), None, Vec::new()),
                        };
                        let endpoint = self.resolve_endpoint(endpoints, endpoint_index, fallback);
                        // Attribute the format retries to the model that
                        // answered: when the fallback answered, the
                        // retry continued the fallback's conversation.
                        for (variant, parsed) in retried {
                            let model = Self::get_model_name(endpoint, variant, 0);
                            let attempts = resolver_errors.model_attempts.entry(model).or_insert(
                                ModelAttempts {
                                    retries: 0,
                                    parsed_retries: 0,
                                },
                            );
                            attempts.retries += 1;
                            if parsed {
                                attempts.parsed_retries += 1;
                            }
                        }
                        println!(
                            " - {}{}",
                            endpoint.name,
                            self.print_api_response(&result, endpoint)
                        );
                        results.push((result, endpoint_index, fallback))
                    }
                    Err(e) => return Err(anyhow::anyhow!("Task failed: {}", e)),
                }
            }

            self.process_results(
                &mut resolved_conflicts,
                &mut resolver_errors,
                &results,
                conflict,
                endpoints,
            );
        }

        Ok((resolved_conflicts, resolver_errors))
    }

    fn resolve_endpoint<'b>(
        &self,
        endpoints: &'b [EndpointConfig],
        endpoint_index: usize,
        fallback: Option<usize>,
    ) -> &'b EndpointConfig {
        match fallback {
            Some(fallback) => &endpoints[endpoint_index].fallbacks[fallback],
            None => &endpoints[endpoint_index],
        }
    }

    fn print_api_response(
        &self,
        api_response: &Result<ApiResponse>,
        endpoint: &EndpointConfig,
    ) -> String {
        api_response
            .as_ref()
            .map(|r| {
                let mut info = String::new();
                for (variant, variants) in r.iter().enumerate() {
                    Self::get_variant_name(endpoint, variant)
                        .map(|x| info.push_str(&format!(" | {x}")));
                    for (beam, entry) in variants.iter().enumerate() {
                        if let Ok(entry) = entry {
                            let beam = if beam > 0 {
                                format!(" ~ #{beam}")
                            } else {
                                String::new()
                            };
                            let duration_info = format!(" {:.1}s", entry.duration);
                            let input_tokens_info = entry
                                .input_tokens
                                .map(|tokens| format!(" {} it", tokens))
                                .unwrap_or_default();
                            let output_tokens_info = entry
                                .output_tokens
                                .map(|tokens| format!(" {} ot", tokens))
                                .unwrap_or_default();
                            let tokens_per_sec_info = if (entry.input_tokens.is_some()
                                || entry.output_tokens.is_some())
                                && entry.duration > 0.0
                            {
                                let total = entry
                                    .input_tokens
                                    .unwrap_or(0)
                                    .saturating_add(entry.output_tokens.unwrap_or(0));
                                format!(" {:.0} t/s", total as f64 / entry.duration)
                            } else {
                                String::new()
                            };
                            let logprob_info = entry
                                .logprob
                                .map(|logprob| format!(" {:.1}%", prob::logprob_to_prob(logprob)))
                                .unwrap_or_default();
                            info.push_str(&format!(
                                "{}{}{}{}{}{}",
                                beam,
                                duration_info,
                                input_tokens_info,
                                output_tokens_info,
                                tokens_per_sec_info,
                                logprob_info,
                            ));
                        }
                    }
                }
                info
            })
            .unwrap_or_default()
    }

    fn get_model_name_multi(
        endpoint: &EndpointConfig,
        variant: usize,
        beam: usize,
        multi: usize,
    ) -> String {
        let variant_name = Self::get_variant_name(endpoint, variant);
        let mut name = endpoint.name.to_string();
        let mut open = false;
        if let Some(variant_name) = *variant_name {
            open = true;
            name.push_str(" (");
            name.push_str(&variant_name);
        }
        if beam > 0 {
            if !open {
                open = true;
                name.push_str(" (");
            }
            name.push_str(&format!("#{}", beam));
        }
        if multi > 0 {
            if !open {
                open = true;
                name.push_str(" (");
            }
            name.push_str(&format!("${}", multi));
        }
        if open {
            name.push(')');
        }
        name
    }

    fn get_model_name(endpoint: &EndpointConfig, variant: usize, beam: usize) -> String {
        Self::get_model_name_multi(endpoint, variant, beam, 0)
    }

    fn get_variant_name(endpoint: &EndpointConfig, variant: usize) -> Box<Option<String>> {
        match &endpoint.config {
            EndpointTypeConfig::OpenAI { variants, .. }
            | EndpointTypeConfig::Anthropic { variants, .. } => {
                if let Some(variants) = variants {
                    if let Some(variant) = variants.get(variant) {
                        return variant.name.clone();
                    } else {
                        assert!(variant == 0);
                    }
                }
                Box::new(None)
            }
            EndpointTypeConfig::Patchpal { .. } => Box::new(None),
        }
    }

    fn validate_resolved_version_not_patch(resolved_version: &str, conflict: &Conflict) -> bool {
        let has_patch_lines = resolved_version
            .lines()
            .any(|line| line.starts_with('+') || line.starts_with('-'));

        if !has_patch_lines {
            return true;
        }

        // Check if conflict_code has lines starting with + or -
        let code_has_patch_lines = conflict
            .conflict_code
            .lines()
            .any(|line| line.starts_with('+') || line.starts_with('-'));

        let patch_has_patch_lines = conflict
            .conflict_patch
            .lines()
            .any(|line| line.chars().nth(1) == Some('+') || line.chars().nth(1) == Some('-'));

        code_has_patch_lines || patch_has_patch_lines
    }

    fn process_results(
        &self,
        resolved_conflicts: &mut Vec<ResolvedConflict>,
        resolver_errors: &mut ResolverErrors,
        results: &Vec<(Result<ApiResponse>, usize, Option<usize>)>,
        conflict: &Conflict,
        endpoints: &[EndpointConfig],
    ) {
        // Indexed by `endpoint.primary as usize`: 0 is non-primary,
        // 1 is primary.
        let mut status = [ClassStatus::new(), ClassStatus::new()];
        let mut local_resolved_conflicts = Vec::new();

        // Validate that the content starts with head_context and ends with tail_context
        for result in results {
            let endpoint_index = result.1;
            let fallback = result.2;
            // Resolve the effective endpoint (the fallback if one was used)
            // so variant names and error attribution are consistent
            let endpoint = self.resolve_endpoint(endpoints, endpoint_index, fallback);
            let result = match &result.0 {
                Ok(r) => r,
                Err(e) => {
                    let model = &endpoint.name;
                    log::error!("Skipping {} due to error: {}", model, e);
                    *resolver_errors.errors.entry(model.to_string()).or_insert(0) += 1;
                    continue;
                }
            };

            let primary = endpoint.primary;

            // Helper for error handling: records the error and marks the
            // class recoverable when the failure may succeed with a
            // larger context.
            let mut record_error = |model: &str, retry: bool| {
                *resolver_errors.errors.entry(model.to_string()).or_insert(0) += 1;
                if retry {
                    status[primary as usize].recoverable = true;
                }
            };
            let mut found_beam0_multi0 = false;

            for (variant, api_response_variant) in result.iter().enumerate() {
                for (beam, api_response_entry) in api_response_variant.iter().enumerate() {
                    let api_response_entry = match api_response_entry {
                        Ok(api_response_entry) => api_response_entry,
                        Err(e) => {
                            let model = Self::get_model_name(endpoint, variant, beam);
                            log::error!("Skipping {} - {}", model, e);
                            record_error(&model, false);
                            continue;
                        }
                    };

                    let resolved_strings = match self.parse_response(&api_response_entry.response) {
                        Ok(resolved_strings) => resolved_strings,
                        Err(e) => {
                            let model = Self::get_model_name(endpoint, variant, beam);
                            log::warn!("Skipping {} - {}", model, e);
                            record_error(&model, beam == 0);
                            continue;
                        }
                    };
                    assert!(!resolved_strings.is_empty());
                    assert!(!api_response_entry.response.is_empty());

                    let mut seen_resolved = std::collections::HashMap::new();
                    for (multi, resolved_string) in resolved_strings.iter().enumerate() {
                        let model = Self::get_model_name_multi(endpoint, variant, beam, multi);
                        let mut resolved_version = resolved_string.to_string();

                        // Strip a spurious leading newline if removing it makes
                        // the resolved version match the head context. This
                        // handles models that emit an extra '\n' after the
                        // patched_code marker without breaking cases where the
                        // head context legitimately starts with '\n'.
                        if !resolved_version.starts_with(&conflict.head_context)
                            && resolved_version.starts_with('\n')
                            && resolved_version[1..].starts_with(&conflict.head_context)
                            && resolved_version[1..conflict.head_context.len()]
                                .chars()
                                .any(|c| !c.is_whitespace())
                        {
                            resolved_version = resolved_version[1..].to_string();
                        }

                        let mut found_context = false;
                        for _ in 0..conflict.nr_head_context_lines.saturating_sub(1).max(1) {
                            if resolved_version.starts_with(&conflict.head_context) {
                                found_context = true;
                                break;
                            }
                            // if conflict.head_context.trim().is_empty() {
                            //     break;
                            // }
                            resolved_version = format!("\n{}", resolved_version);
                        }
                        if !found_context {
                            log::warn!("Skipping {} - doesn't start with head context", model);
                            let len = conflict.head_context.len().min(resolved_string.len());
                            let diff =
                                create_diff(&conflict.head_context, &resolved_string[..len], 1);
                            log::info!("HeadContextDiff:\n{}", diff);
                            record_error(&model, beam == 0 && multi == 0);
                            continue;
                        }
                        let leading_tail_context = if !conflict.head_context.is_empty() {
                            &format!("\n{}", conflict.tail_context)
                        } else {
                            &conflict.tail_context
                        };
                        let mut found_context = false;
                        for _ in 0..conflict.nr_tail_context_lines.saturating_sub(1).max(1) {
                            if resolved_version.ends_with(leading_tail_context) {
                                found_context = true;
                                break;
                            }
                            // if conflict.head_context.trim().is_empty() {
                            //     break;
                            // }
                            resolved_version = format!("{}\n", resolved_version);
                        }
                        if !found_context {
                            log::warn!("Skipping {} - doesn't end with tail context", model);
                            let diff = create_diff(
                                &resolved_string[resolved_string
                                    .len()
                                    .saturating_sub(leading_tail_context.len())..],
                                leading_tail_context,
                                1,
                            );
                            log::info!("TailContextDiff:\n{}", diff);
                            record_error(&model, beam == 0 && multi == 0);
                            continue;
                        }
                        //reduce resolved to the range between head_context and tail_context
                        let context_len = conflict.head_context.len() + conflict.tail_context.len();
                        if resolved_version.len() < context_len {
                            log::warn!(
                                "Skipping {} - resolved content is too short to contain both head and tail context",
                                model
                            );
                            log::trace!("ResolvedContent:\n{}", resolved_string);
                            record_error(&model, beam == 0 && multi == 0);
                            continue;
                        };

                        resolved_version.drain(0..conflict.head_context.len());
                        resolved_version
                            .drain(resolved_version.len() - conflict.tail_context.len()..);

                        if resolved_version.chars().last().is_some_and(|c| c != '\n') {
                            log::warn!(
                                "Skipping {} - resolved content is not newline terminated",
                                model
                            );
                            log::trace!("ResolvedContent:\n{}", resolved_version);
                            record_error(&model, beam == 0 && multi == 0);
                            continue;
                        }

                        if !Self::validate_resolved_version_not_patch(&resolved_version, conflict) {
                            log::warn!("Skipping {} - resolved version looks like a patch", model);
                            log::trace!("ResolvedContent:\n{}", resolved_version);
                            record_error(&model, beam == 0 && multi == 0);
                            continue;
                        }

                        let no_change = resolved_version == conflict.conflict_code;
                        if self.reject_no_change && no_change {
                            log::warn!("Skipping {} - no change detected", model);
                            record_error(&model, beam == 0 && multi == 0);
                            continue;
                        }

                        // Check if this resolved_version is already in the results
                        let key = (endpoint_index, resolved_version.clone());
                        if seen_resolved.contains_key(&key) {
                            log::debug!("Skipping {} - duplicate resolved conflict", model);
                            continue;
                        }
                        seen_resolved.insert(key, model.clone());

                        let input_tokens = api_response_entry.input_tokens;
                        let output_tokens = api_response_entry.output_tokens;
                        let logprob = api_response_entry.logprob;
                        let duration = api_response_entry.duration;
                        local_resolved_conflicts.push(ResolvedConflict {
                            conflict: conflict.clone(),
                            resolved_version,
                            model,
                            duration,
                            input_tokens,
                            output_tokens,
                            logprob,
                            deduplicated_conflicts: Vec::new(),
                            endpoint_index,
                            beam: Some(beam),
                            multi: Some(multi),
                            no_change,
                        });
                        if beam == 0 && multi == 0 {
                            found_beam0_multi0 = true;
                        }
                    }
                }
            }
            if found_beam0_multi0 {
                status[primary as usize].no_solutions = false;
            }
        }

        // In vibe modes a recoverable failure of every primary model
        // discards the non-primary solutions so the file can be retried
        // with an enlarged context. Interactive mode keeps them for
        // review instead.
        let suppress_non_primary = matches!(
            self.resolution_mode,
            ResolutionMode::VibeWithMarkers | ResolutionMode::VibeWithPatchLocator
        );
        let [non_primary, primary] = status;
        if suppress_non_primary
            && ((primary.no_solutions && primary.recoverable)
                || (primary.no_solutions && non_primary.no_solutions && non_primary.recoverable))
        {
            resolver_errors
                .retry_files
                .insert(conflict.file_path.clone());
        } else {
            resolved_conflicts.extend(local_resolved_conflicts);
        }
    }

    /// Wrap `body` in a markdown fence with the given markers on their
    /// own lines: the start marker alone on its line, the body right
    /// after it (it must end with a newline) and the end marker right
    /// after the body.
    fn fenced_block(start: &str, end: &str, body: &str) -> String {
        format!(
            "{fence}\n{start}\n{body}{end}\n{fence}",
            fence = Self::FENCE
        )
    }

    /// Build the DIFF section of the prompt: an intro line naming the
    /// markers, followed by the fenced diff block.
    fn diff_section(intro: String, diff: &str) -> String {
        let diff_block = Self::fenced_block(Self::DIFF_START, Self::DIFF_END, diff);
        format!("{intro}\n\n{diff_block}")
    }

    fn code_snippets(conflict: &Conflict) -> Option<String> {
        let code_snippets = &conflict.code_snippets;
        if code_snippets.is_empty() {
            return None;
        }
        let snippets_with_wrappers = code_snippets
            .iter()
            .filter(|s| conflict.local_start > s.local_start || conflict.local_end < s.local_end)
            .map(|s| {
                format!(
                    "\n{}\n{}{}\n",
                    Self::CODE_SNIPPET_START,
                    s.snippet,
                    Self::CODE_SNIPPET_END
                )
            })
            .collect::<Vec<String>>();
        if snippets_with_wrappers.is_empty() {
            return None;
        }
        let snippets_with_wrappers = snippets_with_wrappers.join("\n");

        let code_snippets_block = Self::fenced_block(
            Self::CODE_SNIPPETS_START,
            Self::CODE_SNIPPETS_END,
            &format!("{snippets_with_wrappers}\n"),
        );

        Some(format!(
            r#"Review the other conflicting CODE SNIPPETS in {file_path} between {code_snippets_start}{code_snippets_end}.

{code_snippets_block}"#,
            code_snippets_start = Self::CODE_SNIPPETS_START,
            code_snippets_end = Self::CODE_SNIPPETS_END,
            file_path = conflict.file_path,
            code_snippets_block = code_snippets_block,
        ))
    }

    fn create_git_diff(&self, conflict: &Conflict) -> Option<String> {
        let mut parts = Vec::new();
        let mut has_diff = false;
        if let Some(diff) = &self.git_diff
            && diff.contains(&conflict.file_path)
        {
            parts.push(Self::diff_section(
                format!(
                    "The PATCH originates from the DIFF between {}{}.",
                    Self::DIFF_START,
                    Self::DIFF_END
                ),
                diff,
            ));
            has_diff = true;
        }
        if conflict.commit_type == CommitType::ConflictAndClean {
            parts.push(Self::diff_section(
                format!(
                    "The DIFF for {} is between {}{}.",
                    conflict.file_path,
                    Self::DIFF_START,
                    Self::DIFF_END
                ),
                conflict.conflict_raw_patch.as_ref().unwrap(),
            ));
            has_diff = true;
        }
        if let Some(snippets) = Self::code_snippets(conflict) {
            parts.push(snippets);
            if has_diff {
                parts.push("Apply only the adapted PATCH, do not apply other parts of the DIFF to the CODE. The entire DIFF will be applied to all CODE SNIPPETS to produce the final PATCHED CODE SNIPPETS. Adapt the PATCH accordingly so the PATCHED CODE works correctly with the PATCHED CODE SNIPPETS.".to_string());
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    /// Create a prompt for the AI to resolve the conflict
    fn create_prompt(&self, conflict: &Conflict) -> String {
        let head_lines = conflict.nr_head_context_lines;
        let tail_lines = conflict.nr_tail_context_lines;

        let context_instruction = if head_lines == 0 && tail_lines == 0 {
            String::new()
        } else if head_lines == 0 {
            format!(
                "\n\nRewrite the {nr_tail_context_lines} line{tail_plural} before {code_end} exactly the same, including all empty lines.",
                nr_tail_context_lines = tail_lines,
                tail_plural = if tail_lines != 1 { "s" } else { "" },
                code_end = Self::CODE_END,
            )
        } else if tail_lines == 0 {
            format!(
                "\n\nRewrite the {nr_head_context_lines} line{head_plural} after {code_start} exactly the same, including all empty lines.",
                nr_head_context_lines = head_lines,
                head_plural = if head_lines != 1 { "s" } else { "" },
                code_start = Self::CODE_START,
            )
        } else {
            format!(
                "\n\nRewrite the {nr_head_context_lines} line{head_plural} after {code_start} and the {nr_tail_context_lines} line{tail_plural} before {code_end} exactly the same, including all empty lines.",
                nr_head_context_lines = head_lines,
                nr_tail_context_lines = tail_lines,
                head_plural = if head_lines != 1 { "s" } else { "" },
                tail_plural = if tail_lines != 1 { "s" } else { "" },
                code_start = Self::CODE_START,
                code_end = Self::CODE_END,
            )
        };

        format!(
            r#"Apply the PATCH between {patch_start}{patch_end} to the CODE between {code_start}{code_end}.

FINALLY answer with the final PATCHED CODE between {patched_code_start}{patched_code_end} instead of markdown fences.{context_instruction}"#,
            patch_start = Self::PATCH_START,
            patch_end = Self::PATCH_END,
            code_start = Self::CODE_START,
            code_end = Self::CODE_END,
            patched_code_start = Self::PATCHED_CODE_START,
            patched_code_end = Self::PATCHED_CODE_END,
            context_instruction = context_instruction,
        )
    }

    fn create_training() -> String {
        let patch_block = Self::fenced_block(
            Self::PATCH_START,
            Self::PATCH_END,
            r#"@@ -1,7 +1,7 @@
 /* upstream patch */
 extern const struct feature default_feat;
 
-static inline const struct feature *get_extra_something(struct object *obj)
+static inline const struct feature *get_special_something(struct device *dev)
 {
 	return &default_feat;
 }
"#,
        );

        let code_block = Self::fenced_block(
            Self::CODE_START,
            Self::CODE_END,
            r#"/* downstream code */
extern struct feat feat;

static inline struct feat *get_extra_something(double option, struct device *obj, int param)
 {	
	return &feat;
}
"#,
        );

        let patched_code_block = Self::fenced_block(
            Self::PATCHED_CODE_START,
            Self::PATCHED_CODE_END,
            r#"/* downstream code */
extern struct feat feat;

static inline struct feat *get_special_something(double option, struct device *dev, int param)
 {	
	return &feat;
}
"#,
        );

        format!(
            r#"Learn from the following training example:

{}

{}

{}"#,
            patch_block, code_block, patched_code_block,
        )
    }

    fn wrap_patch(patch: &str) -> String {
        Self::fenced_block(Self::PATCH_START, Self::PATCH_END, patch)
    }

    fn wrap_code(code: &str) -> String {
        Self::fenced_block(Self::CODE_START, Self::CODE_END, code)
    }

    /// Build the request for `endpoint` and its fallbacks, composing one
    /// conversation per variant from the endpoint/variant context
    /// configuration.
    ///
    /// The fallbacks are part of the request because `ApiClient::query`
    /// tries them automatically when every variant of the endpoint
    /// fails, and each fallback may have its own context configuration.
    ///
    /// Patchpal receives the raw patch and code, since that is its
    /// protocol; chat endpoints receive messages only, so `synthllm`
    /// has no knowledge of patches, code or diffs.
    fn endpoint_request(
        endpoint: &EndpointConfig,
        prompt: &str,
        patch: &str,
        code: &str,
        git_diff: Option<&str>,
        training: &str,
    ) -> Result<ApiRequest> {
        let wrapped_patch = Self::wrap_patch(patch);
        let wrapped_code = Self::wrap_code(code);
        let content = context::ContextContent {
            prompt,
            git_diff,
            training,
            patch: &wrapped_patch,
            code: &wrapped_code,
        };
        let payloads = endpoint
            .chain()
            .map(|endpoint| {
                if matches!(endpoint.config, EndpointTypeConfig::Patchpal { .. }) {
                    // Patchpal takes the raw patch and code: wrapping them
                    // in chat markers would change its protocol.
                    return Ok(vec![RequestPayload::Patchpal {
                        patch: patch.to_string(),
                        code: code.to_string(),
                    }]);
                }
                endpoint
                    .variants()
                    .map(|variant| {
                        context::create_messages(endpoint, &variant, &content)
                            .map(RequestPayload::Messages)
                    })
                    .collect()
            })
            .collect::<Result<_>>()?;
        Ok(ApiRequest { payloads })
    }

    /// Parse the API response into 3 solutions
    fn parse_response(&self, response: &str) -> Result<Vec<String>> {
        log::info!("Response:\n{}", response);
        Self::parse_response_with(response, &self.start_regex, &self.end_regex)
    }

    /// The parser behind `parse_response`, without logging: it is also
    /// used to decide whether a variant answered in the expected format,
    /// before the response is logged for real.
    fn parse_response_with(
        response: &str,
        start_regex: &Regex,
        end_regex: &Regex,
    ) -> Result<Vec<String>> {
        let mut results = Vec::new();
        let mut err: Option<Result<Vec<String>, anyhow::Error>> = None;
        let mut start = 0;

        while let Some(start_match) = start_regex.find_at(response, start) {
            let start_pos = start_match.end();
            let end_match = end_regex.find_at(response, start_pos);
            if end_match.is_none() {
                err = Some(Err(anyhow::anyhow!(
                    "Invalid format: missing {}",
                    Self::PATCHED_CODE_END
                )));
                break;
            }

            let end_match = end_match.unwrap();
            let end_pos = end_match.start();

            let content = &response[start_pos..end_pos];
            results.push(content.to_string());

            start = end_match.end();
        }

        if results.is_empty() {
            match err {
                Some(err) => err,
                None => Err(anyhow::anyhow!("No code blocks found in response")),
            }
        } else {
            Ok(results)
        }
    }

    /// Strip the head and tail context from a parsed PATCHED CODE
    /// payload, mirroring what `process_results` does before validating
    /// it, so the patch detection looks at the code alone.
    fn strip_context<'s>(resolved: &'s str, conflict: &Conflict) -> &'s str {
        let inner = resolved
            .strip_prefix(conflict.head_context.as_str())
            .unwrap_or(resolved);
        inner
            .strip_suffix(conflict.tail_context.as_str())
            .unwrap_or(inner)
    }

    /// Whether a variant needs a format retry, and why.
    ///
    /// Returns `None` when at least one entry of the variant (the answer
    /// or one of its beams) both parses and does not look like a patch.
    fn variant_retry_reason(
        entries: &[Result<ApiResponseEntry>],
        start_regex: &Regex,
        end_regex: &Regex,
        conflict: &Conflict,
    ) -> Option<RetryReason> {
        let mut saw_parseable = false;
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let Ok(parsed) = Self::parse_response_with(&entry.response, start_regex, end_regex)
            else {
                continue;
            };
            saw_parseable = true;
            if parsed.iter().any(|p| {
                Self::validate_resolved_version_not_patch(
                    Self::strip_context(p, conflict),
                    conflict,
                )
            }) {
                return None;
            }
        }
        Some(if saw_parseable {
            RetryReason::PatchLike
        } else {
            RetryReason::ParseFailure
        })
    }

    /// The answer to stack in a retry conversation: the first entry of
    /// the variant, when it succeeded and is not blank. Beams are
    /// derived candidates, not assistant turns, and an empty assistant
    /// turn is rejected by some providers.
    fn retryable_answer(entries: &[Result<ApiResponseEntry>]) -> Option<&str> {
        entries
            .first()?
            .as_ref()
            .ok()
            .map(|entry| entry.response.as_str())
            .filter(|response| !response.trim().is_empty())
    }

    /// Stack the answer of a variant that did not produce usable code
    /// and a user directive explaining what went wrong on the very
    /// messages the variant received, so the model continues its own
    /// answer.
    fn build_retry_request(
        original_messages: &[Message],
        original_response: &str,
        instruction: &str,
    ) -> Vec<Message> {
        let mut messages = original_messages.to_vec();
        messages.push(Message::new(MessageRole::Assistant, original_response));
        messages.push(Message::new(MessageRole::User, instruction));
        messages
    }

    /// The user directive explaining a format failure.
    fn create_retry_instruction() -> String {
        Self::retry_instruction(
            "The previous response did not contain the solution in the \
             expected format: no valid PATCHED CODE block was found.",
            None,
        )
    }

    /// The user directive explaining that the PATCHED CODE block looks
    /// like a patch instead of code.
    fn create_patch_like_retry_instruction() -> String {
        Self::retry_instruction(
            "The previous response contained the solution in the expected \
             format, but the PATCHED CODE block looks like a patch: it \
             contains lines starting with '+' or '-'.",
            Some(
                "The PATCHED CODE must be the complete code with the patch \
                 applied, not a diff or a patch: do not prefix added or removed \
                 lines with '+' or '-' unless they are part of the original \
                 code.",
            ),
        )
    }

    /// Build a retry directive from a reason-specific preamble, the
    /// common instruction to emit the final PATCHED CODE block, an
    /// optional reason-specific clarification and the common example.
    ///
    /// The example deliberately does not embed the original code: it is
    /// fenced and wrapped in the code markers, and showing it inside
    /// the patched code markers invites the model to echo the unpatched
    /// code with the fences, which both the parser and the head/tail
    /// context checks reject. The markers of the example are flush left
    /// because the end marker is matched with a `^` anchored regex.
    fn retry_instruction(preamble: &str, extra: Option<&str>) -> String {
        let mut instruction = format!(
            "{preamble}\n\
             Try again and make sure your answer includes the final \
             PATCHED CODE between the markers {patched_code_start} and \
             {patched_code_end}, each one alone on its line and without \
             markdown fences.\n",
            patched_code_start = Self::PATCHED_CODE_START,
            patched_code_end = Self::PATCHED_CODE_END
        );
        if let Some(extra) = extra {
            instruction.push_str(extra);
            instruction.push('\n');
        }
        instruction.push_str(&format!(
            "\n\
             The block must look like this:\n\
             \n\
             {patched_code_start}\n\
             ... the final patched code, including the unchanged head and tail context lines ...\n\
             {patched_code_end}",
            patched_code_start = Self::PATCHED_CODE_START,
            patched_code_end = Self::PATCHED_CODE_END
        ));
        instruction
    }

    /// The user directive for a retry reason.
    fn create_retry_instruction_for(reason: RetryReason) -> String {
        match reason {
            RetryReason::ParseFailure => Self::create_retry_instruction(),
            RetryReason::PatchLike => Self::create_patch_like_retry_instruction(),
        }
    }

    /// Query the endpoint chain and retry, one variant at a time, the
    /// variants whose answer cannot be used.
    ///
    /// `ApiClient::query` treats any well formed HTTP answer as a
    /// success, but a chat model can answer with prose that contains no
    /// PATCHED CODE block, or with a PATCHED CODE block that looks like
    /// a patch instead of code. Such a variant is retried on its own
    /// with a multi-turn conversation built from the messages it
    /// received, so that the retry continues the chat of the endpoint
    /// that actually answered: when the fallback answered, the retry
    /// goes to the fallback, not to the endpoint that failed. The
    /// instruction explains what went wrong: a missing block, or a
    /// block that looks like a patch.
    ///
    /// A retry that fails is a parse failure, not an endpoint failure:
    /// the fallback chain is not walked again, the original entries are
    /// kept and the caller records the error.
    async fn query_with_retry(
        client: &ApiClient,
        api_request: &ApiRequest,
        endpoint: &EndpointConfig,
        conflict: &Conflict,
        start_regex: &Regex,
        end_regex: &Regex,
    ) -> Result<QueryOutcome> {
        let (mut response, fallback) = client.query(api_request).await?;
        let mut retried = Vec::new();

        // The chain index of the endpoint that answered: 0 is the
        // endpoint itself, 1.. are its fallbacks in configuration order.
        let endpoint_index = fallback.map_or(0, |fallback| fallback + 1);
        let Some(answered_by) = endpoint.chain().nth(endpoint_index) else {
            return Ok(QueryOutcome {
                response,
                fallback,
                retried,
            });
        };
        if !answered_by.supports_multi_turn() {
            return Ok(QueryOutcome {
                response,
                fallback,
                retried,
            });
        }

        for (variant, entries) in response.iter_mut().enumerate() {
            let Some(reason) =
                Self::variant_retry_reason(entries, start_regex, end_regex, conflict)
            else {
                continue;
            };
            let variant_name = Self::get_variant_name(answered_by, variant);
            let variant_pipe = variant_name
                .as_deref()
                .map(|name| format!(" | {}", name))
                .unwrap_or_default();
            // Model name including the variant name, used in log messages
            let model = Self::get_model_name(answered_by, variant, 0);
            let Some(RequestPayload::Messages(messages)) =
                api_request.payload(endpoint_index, variant)
            else {
                continue;
            };
            let Some(answer) = Self::retryable_answer(entries) else {
                log::warn!("Not retrying {}: no answer to continue", model);
                continue;
            };
            let retry = Self::build_retry_request(
                messages,
                answer,
                &Self::create_retry_instruction_for(reason),
            );

            // The retry may replace the answer: log the original one, so
            // that the failure stays diagnosable.
            log::info!("Response ({}):\n{}", reason.description(), answer);

            println!(
                " - {} retrying ({}){}",
                answered_by.name,
                reason.description(),
                variant_pipe
            );
            let parsed = match client
                .query_variant(&RequestPayload::Messages(retry), endpoint_index, variant)
                .await
            {
                Ok(retry) if !retry.entries.iter().all(Result::is_err) => {
                    let parsed = Self::variant_retry_reason(
                        &retry.entries,
                        start_regex,
                        end_regex,
                        conflict,
                    )
                    .is_none();
                    *entries = retry.entries;
                    parsed
                }
                Ok(_) => {
                    log::warn!("Retry of {} produced no usable answer", model);
                    false
                }
                Err(e) => {
                    log::warn!("Retry of {} failed: {:#}", model, e);
                    false
                }
            };
            retried.push((variant, parsed));
        }

        Ok(QueryOutcome {
            response,
            fallback,
            retried,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    fn usable_answer() -> String {
        format!(
            "{start}\nctx1\nnew line\nctx2\n{end}",
            start = ConflictResolver::PATCHED_CODE_START,
            end = ConflictResolver::PATCHED_CODE_END
        )
    }

    fn response_entry(response: &str) -> Result<ApiResponseEntry> {
        Ok(ApiResponseEntry {
            response: response.to_string(),
            logprob: None,
            input_tokens: None,
            output_tokens: None,
            duration: 0.0,
        })
    }

    fn answered(response: &ApiResponse) -> bool {
        let conflict = test_conflict();
        response.iter().any(|entries| {
            ConflictResolver::variant_retry_reason(
                entries,
                &ConflictResolver::start_regex(),
                &ConflictResolver::end_regex(),
                &conflict,
            )
            .is_none()
        })
    }

    fn openai_reply(content: &str, finish_reason: &str) -> Value {
        json!({"choices": [{"message": {"content": content}, "finish_reason": finish_reason}],
               "usage": {"prompt_tokens": 17, "completion_tokens": 23, "total_tokens": 40}})
    }

    /// A fake OpenAI-compatible server on an ephemeral port, so that the
    /// tests run the real HTTP client without a service or credentials.
    struct FakeOpenAi {
        url: String,
        requests: Arc<Mutex<Vec<Value>>>,
        shutdown: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl FakeOpenAi {
        fn new(reply: impl Fn(&Value) -> Value + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            );
            let requests = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let recorded = requests.clone();
            let stopped = shutdown.clone();
            let thread = thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("fake HTTP accept: {error}"),
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let request = Self::read_request(&mut stream);
                    recorded.lock().unwrap().push(request.clone());
                    let body = reply(&request).to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                }
            });
            Self {
                url,
                requests,
                shutdown,
                thread: Some(thread),
            }
        }

        fn read_request(stream: &mut TcpStream) -> Value {
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = stream.read(&mut buffer).expect("fake HTTP read");
                assert_ne!(count, 0, "incomplete fake HTTP request");
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .expect("Content-Length header");
                    let start = end + 4;
                    if bytes.len() >= start + length {
                        return serde_json::from_slice(&bytes[start..start + length]).unwrap();
                    }
                }
            }
        }

        fn endpoint(&self, name: &str) -> EndpointConfig {
            serde_yaml::from_str(&format!(
                "name: {name}\nurl: {}\ntype: openai\ndelay: 0\nretries: 0\ntimeout: 2000\njson: {{model: {name}}}\n",
                self.url
            ))
            .unwrap()
        }

        fn requests(&self) -> Vec<Value> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for FakeOpenAi {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Relaxed);
            let result = self.thread.take().unwrap().join();
            if !thread::panicking() {
                result.expect("fake HTTP server panicked");
            }
        }
    }

    fn test_conflict() -> Conflict {
        Conflict::default()
    }

    fn patch_like_answer() -> String {
        format!(
            "{start}\n-old line\n+new line\n{end}",
            start = ConflictResolver::PATCHED_CODE_START,
            end = ConflictResolver::PATCHED_CODE_END
        )
    }

    async fn query(endpoint: &EndpointConfig) -> QueryOutcome {
        let client = ApiClient::new(
            endpoint.clone(),
            None,
            ConflictResolver::patched_code_markers(),
        );
        let request = ConflictResolver::endpoint_request(
            endpoint, "PROMPT", "PATCH", "CODE", None, "TRAINING",
        )
        .unwrap();
        ConflictResolver::query_with_retry(
            &client,
            &request,
            endpoint,
            &test_conflict(),
            &ConflictResolver::start_regex(),
            &ConflictResolver::end_regex(),
        )
        .await
        .unwrap()
    }

    #[test]
    fn test_variant_retry_reason() {
        let start = ConflictResolver::start_regex();
        let end = ConflictResolver::end_regex();
        let conflict = test_conflict();
        // A transport error is not an answer.
        assert_eq!(
            ConflictResolver::variant_retry_reason(
                &[Err(anyhow::anyhow!("boom"))],
                &start,
                &end,
                &conflict
            ),
            Some(RetryReason::ParseFailure)
        );
        // A well formed but unparseable answer is a parse failure.
        assert_eq!(
            ConflictResolver::variant_retry_reason(
                &[response_entry("hello")],
                &start,
                &end,
                &conflict
            ),
            Some(RetryReason::ParseFailure)
        );
        // An answer whose PATCHED CODE block looks like a patch is a
        // patch-like output, not a parse failure.
        assert_eq!(
            ConflictResolver::variant_retry_reason(
                &[response_entry(&patch_like_answer())],
                &start,
                &end,
                &conflict
            ),
            Some(RetryReason::PatchLike)
        );
        // A usable beam is enough: the whole cohort is preserved.
        assert_eq!(
            ConflictResolver::variant_retry_reason(
                &[
                    response_entry(&patch_like_answer()),
                    response_entry(&usable_answer()),
                ],
                &start,
                &end,
                &conflict
            ),
            None
        );
        assert_eq!(
            ConflictResolver::variant_retry_reason(
                &[response_entry(&usable_answer())],
                &start,
                &end,
                &conflict
            ),
            None
        );
    }

    #[test]
    fn test_strip_context() {
        let conflict = Conflict {
            head_context: "head\n".to_string(),
            tail_context: "tail\n".to_string(),
            ..Default::default()
        };
        // The parsed payload carries the context around the code.
        assert_eq!(
            ConflictResolver::strip_context("head\ncode\ntail\n", &conflict),
            "code\n"
        );
        // Without the leading newline before the tail context: the
        // extra newline stays, which is harmless for the patch check.
        assert_eq!(
            ConflictResolver::strip_context("head\ncode\n\ntail\n", &conflict),
            "code\n\n"
        );
        // Context that does not match is left alone.
        assert_eq!(
            ConflictResolver::strip_context("other\ncode\nother\n", &conflict),
            "other\ncode\nother\n"
        );
    }

    #[test]
    fn test_retryable_answer() {
        assert_eq!(
            ConflictResolver::retryable_answer(&[response_entry("hello")]),
            Some("hello")
        );
        // An empty assistant turn is rejected by some providers.
        for empty in ["", " \t\r\n"] {
            assert!(
                ConflictResolver::retryable_answer(&[response_entry(empty)]).is_none(),
                "{empty:?}"
            );
        }
        // Only the first entry can supply the conversation: beams are
        // derived candidates, not assistant turns.
        assert!(
            ConflictResolver::retryable_answer(&[
                Err(anyhow::anyhow!("boom")),
                response_entry("beam"),
            ])
            .is_none()
        );
        assert!(ConflictResolver::retryable_answer(&[]).is_none());
    }

    #[test]
    fn test_retry_instruction_is_parseable() {
        let instruction = ConflictResolver::create_retry_instruction();
        // A fenced example would invite the model to echo the fences.
        assert!(!instruction.contains(ConflictResolver::FENCE));
        let parsed = ConflictResolver::parse_response_with(
            &instruction,
            &ConflictResolver::start_regex(),
            &ConflictResolver::end_regex(),
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[test]
    fn test_patch_like_retry_instruction_is_parseable() {
        let instruction = ConflictResolver::create_patch_like_retry_instruction();
        // A fenced example would invite the model to echo the fences.
        assert!(!instruction.contains(ConflictResolver::FENCE));
        assert!(instruction.contains("looks like a patch"));
        let parsed = ConflictResolver::parse_response_with(
            &instruction,
            &ConflictResolver::start_regex(),
            &ConflictResolver::end_regex(),
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
    }

    #[test]
    fn test_retry_instruction_for() {
        assert_eq!(
            ConflictResolver::create_retry_instruction_for(RetryReason::ParseFailure),
            ConflictResolver::create_retry_instruction()
        );
        assert_eq!(
            ConflictResolver::create_retry_instruction_for(RetryReason::PatchLike),
            ConflictResolver::create_patch_like_retry_instruction()
        );
    }

    #[test]
    fn test_build_retry_request_stacks_the_answer() {
        let endpoint: EndpointConfig =
            serde_yaml::from_str("name: e\nurl: https://example.com\ntype: openai\n").unwrap();
        let request = ConflictResolver::endpoint_request(
            &endpoint, "PROMPT", "PATCH", "CODE", None, "TRAINING",
        )
        .unwrap();
        let Some(RequestPayload::Messages(messages)) = request.payload(0, 0) else {
            panic!("expected chat messages");
        };
        let instruction = ConflictResolver::create_retry_instruction();
        let retry = ConflictResolver::build_retry_request(messages, "bad answer", &instruction);
        assert_eq!(retry.len(), messages.len() + 2);
        // The retry conversation replays the original one verbatim.
        assert_eq!(&retry[..messages.len()], messages.as_slice());
        assert_eq!(retry[messages.len()].role, MessageRole::Assistant);
        assert_eq!(retry[messages.len()].content, "bad answer");
        assert_eq!(retry[messages.len() + 1].role, MessageRole::User);
        assert_eq!(retry[messages.len() + 1].content, instruction);
    }

    #[tokio::test]
    async fn test_retry_continues_the_variant_that_did_not_parse() {
        let server = FakeOpenAi::new(|request| {
            if request["messages"].as_array().unwrap().len() == 2 {
                openai_reply("no markers here", "stop")
            } else {
                openai_reply(&usable_answer(), "stop")
            }
        });
        let endpoint = server.endpoint("primary");
        let QueryOutcome {
            response,
            fallback,
            retried,
        } = query(&endpoint).await;
        assert!(fallback.is_none());
        assert!(answered(&response));
        assert_eq!(retried, [(0, true)]);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let retry = requests[1]["messages"].as_array().unwrap();
        assert_eq!(retry.len(), 4);
        assert_eq!(
            &retry[..2],
            requests[0]["messages"].as_array().unwrap().as_slice()
        );
        assert_eq!(
            retry[2],
            json!({"role": "assistant", "content": "no markers here"})
        );
        assert_eq!(retry[3]["role"], "user");
        assert!(
            retry[3]["content"]
                .as_str()
                .unwrap()
                .contains(ConflictResolver::PATCHED_CODE_START)
        );
    }

    #[tokio::test]
    async fn test_patch_like_answer_triggers_patch_like_retry() {
        // The answer parses but its PATCHED CODE block looks like a
        // patch: the retry must carry the patch-specific instruction,
        // not the generic parse-failure one.
        let server = FakeOpenAi::new(|request| {
            if request["messages"].as_array().unwrap().len() == 2 {
                openai_reply(&patch_like_answer(), "stop")
            } else {
                openai_reply(&usable_answer(), "stop")
            }
        });
        let endpoint = server.endpoint("primary");
        let QueryOutcome {
            response,
            fallback,
            retried,
        } = query(&endpoint).await;
        assert!(fallback.is_none());
        assert!(answered(&response));
        assert_eq!(retried, [(0, true)]);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let retry = requests[1]["messages"].as_array().unwrap();
        assert_eq!(retry.len(), 4);
        assert_eq!(
            retry[2],
            json!({"role": "assistant", "content": patch_like_answer()})
        );
        let instruction = retry[3]["content"].as_str().unwrap();
        assert!(instruction.contains("looks like a patch"), "{instruction}");
        assert!(!instruction.contains("no valid PATCHED CODE block was found"));
    }

    #[tokio::test]
    async fn test_retry_goes_to_the_fallback_that_answered() {
        // The primary fails before answering, so the fallback is
        // queried; the fallback answers without the markers, so the
        // retry must continue the fallback's conversation, not the
        // primary's.
        let server = FakeOpenAi::new(|request| {
            if request["model"] == "primary" {
                json!({"error": {"type": "exceed_context_size_error", "message": "too long"}})
            } else if request["messages"].as_array().unwrap().len() == 2 {
                openai_reply("fallback malformed", "stop")
            } else {
                openai_reply(&usable_answer(), "stop")
            }
        });
        let mut endpoint = server.endpoint("primary");
        endpoint.fallbacks.push(server.endpoint("fallback"));
        let QueryOutcome {
            response,
            fallback,
            retried,
        } = query(&endpoint).await;
        assert_eq!(fallback, Some(0));
        assert!(answered(&response));
        // The retry continued the fallback's conversation.
        assert_eq!(retried, [(0, true)]);
        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .map(|r| r["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["primary", "fallback", "fallback"]
        );
        let retry = requests[2]["messages"].as_array().unwrap();
        assert_eq!(retry.len(), 4);
        assert_eq!(
            &retry[..2],
            requests[1]["messages"].as_array().unwrap().as_slice()
        );
        assert_eq!(
            retry[2],
            json!({"role": "assistant", "content": "fallback malformed"})
        );
    }

    #[tokio::test]
    async fn test_failed_retry_keeps_the_original_answer() {
        // A retry that fails is a parse failure, not an endpoint
        // failure: the original entries are kept and no fallback is
        // walked again.
        let server = FakeOpenAi::new(|request| {
            if request["messages"].as_array().unwrap().len() == 2 {
                openai_reply("original malformed", "stop")
            } else {
                // The retry is truncated: the client returns an Err entry.
                openai_reply("truncated", "length")
            }
        });
        let endpoint = server.endpoint("primary");
        let QueryOutcome {
            response,
            fallback,
            retried,
        } = query(&endpoint).await;
        assert!(fallback.is_none());
        // The retry was issued but did not parse.
        assert_eq!(retried, [(0, false)]);
        assert_eq!(
            response[0][0].as_ref().unwrap().response,
            "original malformed"
        );
        assert_eq!(server.requests().len(), 2);
    }

    fn local_config(endpoints: Vec<EndpointConfig>) -> Config {
        serde_json::from_value(json!({ "endpoints": endpoints })).unwrap()
    }

    #[tokio::test]
    async fn test_benchmark_counts_format_retries() {
        // "good" parses after the retry, "bad" does not: the counters
        // must tell the retries issued from the retries that succeeded.
        let server = FakeOpenAi::new(|request| {
            let retry = request["messages"].as_array().unwrap().len() > 2;
            if request["model"] == "good" && retry {
                openai_reply(&usable_answer(), "stop")
            } else {
                openai_reply("malformed", "stop")
            }
        });
        let config = local_config(vec![server.endpoint("good"), server.endpoint("bad")]);
        let resolver = ConflictResolver::new(
            &config,
            None,
            true,
            None,
            false,
            false,
            ResolutionMode::Interactive,
        );
        let conflict = Conflict {
            file_path: "a.c".to_string(),
            ..Default::default()
        };
        let conflicts = BTreeMap::from([(conflict.file_path.clone(), vec![conflict])]);
        let (resolved, errors) = resolver.resolve_conflicts(&conflicts, &[]).await.unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(errors.model_attempts["good"].retries, 1);
        assert_eq!(errors.model_attempts["good"].parsed_retries, 1);
        assert_eq!(errors.model_attempts["bad"].retries, 1);
        assert_eq!(errors.model_attempts["bad"].parsed_retries, 0);
    }

    #[tokio::test]
    async fn test_no_chat_is_not_retried() {
        let server = FakeOpenAi::new(|request| {
            assert!(request.get("prompt").is_some());
            json!({"choices": [{"text": "malformed completion", "finish_reason": "stop"}]})
        });
        let mut endpoint = server.endpoint("completion");
        if let EndpointTypeConfig::OpenAI { no_chat, .. } = &mut endpoint.config {
            *no_chat = true;
        }
        let QueryOutcome {
            response, retried, ..
        } = query(&endpoint).await;
        assert!(retried.is_empty());
        assert_eq!(
            response[0][0].as_ref().unwrap().response,
            "malformed completion"
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn test_empty_code_can_accept_inserted_content() {
        let config = Config::load_from_str(
            "endpoints:\n  - name: e\n    url: https://example.com\n    type: openai\n",
            std::path::Path::new("test.yaml"),
        )
        .unwrap();
        let resolver = ConflictResolver::new(
            &config,
            None,
            true,
            None,
            false,
            false,
            ResolutionMode::Interactive,
        );
        let endpoints = config.get_all_endpoints();
        // A conflict with an empty conflict_code is a pure insertion
        // point: the resolved version only adds lines.
        let conflict = Conflict {
            file_path: "a.c".to_string(),
            commit_type: CommitType::Conflict,
            ..Default::default()
        };
        let response = format!(
            "{}\ninserted\n{}",
            ConflictResolver::PATCHED_CODE_START,
            ConflictResolver::PATCHED_CODE_END,
        );
        let results = vec![(Ok(vec![vec![response_entry(&response)]]), 0, None)];
        let mut resolved = Vec::new();
        let mut errors = ResolverErrors {
            errors: HashMap::new(),
            retry_files: HashSet::new(),
            model_attempts: HashMap::new(),
        };
        resolver.process_results(&mut resolved, &mut errors, &results, &conflict, endpoints);
        assert!(errors.errors.is_empty());
        assert!(errors.retry_files.is_empty());
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].resolved_version, "inserted\n");
    }

    #[tokio::test]
    async fn test_clean_hunks_skip_non_primary_conversations() {
        let server = FakeOpenAi::new(|_| openai_reply(&usable_answer(), "stop"));
        let mut endpoint = server.endpoint("secondary");
        endpoint.primary = false;
        let config = local_config(vec![endpoint]);
        let resolver = ConflictResolver::new(
            &config,
            None,
            true,
            None,
            false,
            false,
            ResolutionMode::Interactive,
        );
        let conflict = Conflict {
            file_path: "a.c".to_string(),
            commit_type: CommitType::Clean,
            ..Default::default()
        };
        let conflicts = BTreeMap::from([(conflict.file_path.clone(), vec![conflict])]);
        let (resolved, _) = resolver.resolve_conflicts(&conflicts, &[]).await.unwrap();
        assert!(resolved.is_empty());
        assert!(server.requests().is_empty());
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
