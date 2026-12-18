// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2025-2026  Red Hat, Inc.

use crate::bench_args::BenchArgs;
use crate::conflict_resolver::ConflictResolver;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::Path;
use synthcore::conflict::Conflict;
use synthcore::diff::create_diff;
use synthcore::git_utils::{ContextLines, GitUtils, ResolutionMode};
use synthllm::config::{Config, EndpointTypeConfig};
use synthllm::prob::logprob_to_prob;

#[derive(Debug)]
pub struct TestEntry {
    patch: String,
    code: String,
    patch_commit_hash: String,
    code_commit_hash: String,
    patched_code: String,
    filename: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
struct TestResult {
    entry_index: usize,
    model: String,
    correct: bool,
    correct_aligned: bool,
    correct_stripped: bool,
    duration: f64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    logprob: Option<f64>,
    failed_patched_code: Option<String>,
    error: bool,
    patch_commit_hash: String,
    code_commit_hash: String,
    /// Set only on a format-retry record: it is a statistic, not an
    /// accuracy result of the model.
    format_retries: Option<usize>,
    parsed_retries: Option<usize>,
}

#[derive(Debug)]
pub enum LogprobType {
    Global,
    Errors,
    Incorrect,
    CorrectStripped,
    CorrectAligned,
    Correct,
    COUNT,
}

#[derive(Debug)]
struct ModelStats {
    total: usize,
    correct: usize,
    correct_aligned: usize,
    correct_stripped: usize,
    error: usize,
    accuracy: f64,
    accuracy_aligned: f64,
    accuracy_stripped: f64,
    error_rate: f64,
    avg_input_tokens: f64,
    avg_output_tokens: f64,
    avg_logprob: [f64; LogprobType::COUNT as usize],
    std_logprob: [f64; LogprobType::COUNT as usize],
    avg_duration: f64,
}

#[derive(Debug)]
pub struct Bench {
    results: Vec<TestResult>,
    model_stats: HashMap<String, ModelStats>,
    /// Format-retry statistics per model: (retries issued, retries that parsed).
    retry_stats: HashMap<String, (usize, usize)>,
    git_diffs: HashMap<String, Option<String>>,
    line_number_re: regex::Regex,
}

impl Default for Bench {
    fn default() -> Self {
        Self::new()
    }
}

impl Bench {
    fn line_number_regex() -> regex::Regex {
        regex::Regex::new(r"^@@ -\d+,\d+ \+\d+,\d+ @@").unwrap()
    }
    pub fn new() -> Self {
        Bench {
            results: Vec::new(),
            model_stats: HashMap::new(),
            retry_stats: HashMap::new(),
            git_diffs: HashMap::new(),
            line_number_re: Self::line_number_regex(),
        }
    }

    pub fn load_database<P: AsRef<Path>>(path: P) -> Result<Vec<TestEntry>> {
        let file = File::open(path.as_ref())?;
        let mut reader = csv::Reader::from_reader(file);
        let mut entries = Vec::new();

        for result in reader.records() {
            let record = result?;
            if record.len() < 6 {
                continue;
            }
            let description = record
                .get(2)
                .ok_or_else(|| anyhow::anyhow!("Failed to get description from CSV record"))?;
            let mut split_desc = description.splitn(2, " / ");
            let code_commit_hash = split_desc.next().unwrap_or("").trim().to_string();
            let code_commit_hash = format!("{}^", code_commit_hash);
            let mut split_desc = split_desc.next().unwrap_or("").split('\n');
            let patch_commit_hash = split_desc.next().unwrap_or("").trim().to_string();
            let patch = record.get(3).unwrap_or("").to_string();
            let code = record.get(4).unwrap_or("").to_string();
            let patched_code = record.get(5).unwrap_or("").to_string();
            let filename = split_desc.next().unwrap_or("").trim().to_string();

            let entry = TestEntry {
                patch,
                code,
                patch_commit_hash,
                code_commit_hash,
                patched_code,
                filename,
            };
            entries.push(entry);
        }

        Ok(entries)
    }

    fn save_checkpoint(&mut self, args: &BenchArgs) -> Result<()> {
        let file = File::create(&args.checkpoint_path)?;
        let mut writer = csv::Writer::from_writer(file);
        for result in &self.results {
            writer.serialize(result)?;
        }
        writer.flush()?;
        self.calculate_stats(args);
        Ok(())
    }

    fn load_checkpoint(&mut self, args: &BenchArgs) -> Result<()> {
        if !Path::new(&args.checkpoint_path).exists() {
            return Ok(());
        }

        let file = File::open(&args.checkpoint_path)?;
        let mut reader = csv::Reader::from_reader(file);

        for result in reader.deserialize() {
            let result: TestResult = result.with_context(|| "Failed to parse test result")?;
            self.results.push(result);
        }

        self.calculate_stats(args);

        Ok(())
    }

    fn calculate_stats(&mut self, args: &BenchArgs) {
        // Initialize stats for all models
        let mut model_totals = HashMap::new();
        let mut model_correct = HashMap::new();
        let mut model_correct_aligned = HashMap::new();
        let mut model_correct_stripped = HashMap::new();
        let mut model_tokens = HashMap::new();
        let mut model_input_tokens = HashMap::new();
        let mut model_logprob = Vec::with_capacity(LogprobType::COUNT as usize);
        for _ in 0..LogprobType::COUNT as usize {
            model_logprob.push(HashMap::new());
        }
        let mut model_durations = HashMap::new();
        let mut model_errors = HashMap::new();
        let mut format_retries = HashMap::<String, (usize, usize)>::new();

        // Collect all results by model
        for result in self
            .results
            .iter()
            .filter(|x| args.max_entries.is_none() || x.entry_index < args.max_entries.unwrap())
        {
            let model = &result.model;
            // A format-retry record is a statistic, not an evaluation of
            // the model: it must not count as an attempt.
            if let Some(retries) = result.format_retries {
                let (total, parsed) = format_retries.entry(model.to_string()).or_default();
                *total += retries;
                *parsed += result.parsed_retries.unwrap_or_default();
                continue;
            }
            *model_totals.entry(model.clone()).or_insert(0) += 1;
            if result.correct {
                *model_correct.entry(model.clone()).or_insert(0) += 1;
            }
            if result.correct_aligned {
                *model_correct_aligned.entry(model.clone()).or_insert(0) += 1;
            }
            if result.correct_stripped {
                *model_correct_stripped.entry(model.clone()).or_insert(0) += 1;
            }
            if let Some(input_tokens) = result.input_tokens {
                model_input_tokens
                    .entry(model.clone())
                    .or_insert_with(Vec::new)
                    .push(input_tokens);
            }
            if let Some(output_tokens) = result.output_tokens {
                model_tokens
                    .entry(model.clone())
                    .or_insert_with(Vec::new)
                    .push(output_tokens);
            }
            if let Some(logprob) = result.logprob {
                model_logprob[LogprobType::Global as usize]
                    .entry(model.clone())
                    .or_insert_with(Vec::new)
                    .push(logprob);
                if result.error {
                    assert!(!result.correct);
                    assert!(!result.correct_aligned);
                    assert!(!result.correct_stripped);
                    model_logprob[LogprobType::Errors as usize]
                        .entry(model.clone())
                        .or_insert_with(Vec::new)
                        .push(logprob);
                }
                if result.correct {
                    assert!(!result.error);
                    assert!(result.correct_aligned);
                    assert!(result.correct_stripped);
                    model_logprob[LogprobType::Correct as usize]
                        .entry(model.clone())
                        .or_insert_with(Vec::new)
                        .push(logprob);
                }
                if result.correct_aligned {
                    assert!(!result.error);
                    assert!(result.correct_aligned);
                    model_logprob[LogprobType::CorrectAligned as usize]
                        .entry(model.clone())
                        .or_insert_with(Vec::new)
                        .push(logprob);
                }
                if result.correct_stripped {
                    assert!(!result.error);
                    model_logprob[LogprobType::CorrectStripped as usize]
                        .entry(model.clone())
                        .or_insert_with(Vec::new)
                        .push(logprob);
                } else {
                    assert!(!result.error);
                    model_logprob[LogprobType::Incorrect as usize]
                        .entry(model.clone())
                        .or_insert_with(Vec::new)
                        .push(logprob);
                }
            }
            if result.duration.is_normal() {
                model_durations
                    .entry(model.clone())
                    .or_insert_with(Vec::new)
                    .push(result.duration);
            }
            if result.error {
                *model_errors.entry(model.clone()).or_insert(0) += 1;
            }
        }

        // Calculate final stats
        self.model_stats.clear();
        for (model, total) in model_totals {
            let correct = model_correct.get(&model).copied().unwrap_or(0);
            let accuracy = correct as f64 / total as f64;
            let correct_aligned = model_correct_aligned.get(&model).copied().unwrap_or(0);
            let accuracy_aligned = correct_aligned as f64 / total as f64;
            let correct_stripped = model_correct_stripped.get(&model).copied().unwrap_or(0);
            let accuracy_stripped = correct_stripped as f64 / total as f64;
            let error = model_errors.get(&model).copied().unwrap_or(0);
            let error_rate = error as f64 / total as f64;

            let avg_input_tokens = model_input_tokens
                .get(&model)
                .map(|tokens| tokens.iter().sum::<u64>() as f64 / tokens.len() as f64)
                .unwrap_or(f64::INFINITY);

            let avg_output_tokens = model_tokens
                .get(&model)
                .map(|tokens| tokens.iter().sum::<u64>() as f64 / tokens.len() as f64)
                .unwrap_or(f64::INFINITY);

            let avg_logprob = [
                model_logprob[LogprobType::Global as usize]
                    .get(&model)
                    .map(|logprob| logprob.iter().sum::<f64>() / logprob.len() as f64)
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::Errors as usize]
                    .get(&model)
                    .map(|logprob| logprob.iter().sum::<f64>() / logprob.len() as f64)
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::Incorrect as usize]
                    .get(&model)
                    .map(|logprob| logprob.iter().sum::<f64>() / logprob.len() as f64)
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::CorrectStripped as usize]
                    .get(&model)
                    .map(|logprob| logprob.iter().sum::<f64>() / logprob.len() as f64)
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::CorrectAligned as usize]
                    .get(&model)
                    .map(|logprob| logprob.iter().sum::<f64>() / logprob.len() as f64)
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::Correct as usize]
                    .get(&model)
                    .map(|logprob| logprob.iter().sum::<f64>() / logprob.len() as f64)
                    .unwrap_or(f64::INFINITY),
            ];

            let std_logprob = [
                model_logprob[LogprobType::Global as usize]
                    .get(&model)
                    .map(|logprob| {
                        let avg = logprob.iter().map(|x| logprob_to_prob(*x)).sum::<f64>()
                            / logprob.len() as f64;
                        let variance = logprob
                            .iter()
                            .map(|x| (logprob_to_prob(*x) - avg).powi(2))
                            .sum::<f64>()
                            / logprob.len() as f64;
                        variance.sqrt()
                    })
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::Errors as usize]
                    .get(&model)
                    .map(|logprob| {
                        let avg = logprob.iter().map(|x| logprob_to_prob(*x)).sum::<f64>()
                            / logprob.len() as f64;
                        let variance = logprob
                            .iter()
                            .map(|x| (logprob_to_prob(*x) - avg).powi(2))
                            .sum::<f64>()
                            / logprob.len() as f64;
                        variance.sqrt()
                    })
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::Incorrect as usize]
                    .get(&model)
                    .map(|logprob| {
                        let avg = logprob.iter().map(|x| logprob_to_prob(*x)).sum::<f64>()
                            / logprob.len() as f64;
                        let variance = logprob
                            .iter()
                            .map(|x| (logprob_to_prob(*x) - avg).powi(2))
                            .sum::<f64>()
                            / logprob.len() as f64;
                        variance.sqrt()
                    })
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::CorrectStripped as usize]
                    .get(&model)
                    .map(|logprob| {
                        let avg = logprob.iter().map(|x| logprob_to_prob(*x)).sum::<f64>()
                            / logprob.len() as f64;
                        let variance = logprob
                            .iter()
                            .map(|x| (logprob_to_prob(*x) - avg).powi(2))
                            .sum::<f64>()
                            / logprob.len() as f64;
                        variance.sqrt()
                    })
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::CorrectAligned as usize]
                    .get(&model)
                    .map(|logprob| {
                        let avg = logprob.iter().map(|x| logprob_to_prob(*x)).sum::<f64>()
                            / logprob.len() as f64;
                        let variance = logprob
                            .iter()
                            .map(|x| (logprob_to_prob(*x) - avg).powi(2))
                            .sum::<f64>()
                            / logprob.len() as f64;
                        variance.sqrt()
                    })
                    .unwrap_or(f64::INFINITY),
                model_logprob[LogprobType::Correct as usize]
                    .get(&model)
                    .map(|logprob| {
                        let avg = logprob.iter().map(|x| logprob_to_prob(*x)).sum::<f64>()
                            / logprob.len() as f64;
                        let variance = logprob
                            .iter()
                            .map(|x| (logprob_to_prob(*x) - avg).powi(2))
                            .sum::<f64>()
                            / logprob.len() as f64;
                        variance.sqrt()
                    })
                    .unwrap_or(f64::INFINITY),
            ];

            let avg_duration = model_durations
                .get(&model)
                .map(|durations| durations.iter().sum::<f64>() / durations.len() as f64)
                .unwrap_or(f64::INFINITY);

            self.model_stats.insert(
                model,
                ModelStats {
                    total,
                    correct,
                    correct_aligned,
                    correct_stripped,
                    error,
                    accuracy,
                    accuracy_aligned,
                    accuracy_stripped,
                    error_rate,
                    avg_input_tokens,
                    avg_output_tokens,
                    avg_logprob,
                    std_logprob,
                    avg_duration,
                },
            );
        }
        self.retry_stats = format_retries;
        self.print_results();
    }

    fn print_results(&self) {
        println!("\n=== MODEL ACCURACY RESULTS ===");
        // A model with retry statistics always has at least one evaluation
        // row (see process_results), so an empty model_stats means there is
        // nothing to report at all.
        if self.model_stats.is_empty() {
            println!("No results available");
            return;
        }

        let mut sorted_stats: Vec<_> = self.model_stats.iter().collect();
        sorted_stats.sort_by(|a, b| b.1.accuracy.partial_cmp(&a.1.accuracy).unwrap());

        for (model, stats) in sorted_stats {
            println!("\nModel: {}", model);
            println!(
                "  Accuracy: {:.2}% ({}/{})",
                stats.accuracy * 100.0,
                stats.correct,
                stats.total
            );
            if stats.accuracy_aligned.is_finite() {
                println!(
                    "  Accuracy (aligned): {:.2}% ({}/{})",
                    stats.accuracy_aligned * 100.0,
                    stats.correct_aligned,
                    stats.total
                );
            }
            if stats.accuracy_stripped.is_finite() {
                println!(
                    "  Accuracy (stripped): {:.2}% ({}/{})",
                    stats.accuracy_stripped * 100.0,
                    stats.correct_stripped,
                    stats.total
                );
            }
            if stats.error_rate.is_finite() {
                println!(
                    "  Error Rate: {:.2}% ({}/{})",
                    stats.error_rate * 100.0,
                    stats.error,
                    stats.total
                );
            }
            Self::print_retry_stats(&self.retry_stats, model);
            if stats.avg_input_tokens.is_finite() {
                println!("  Average input tokens: {:.2}", stats.avg_input_tokens);
            }
            if stats.avg_output_tokens.is_finite() {
                println!("  Average output tokens: {:.2}", stats.avg_output_tokens);
            }
            if stats.avg_duration.is_normal() {
                println!("  Average duration: {:.2} s", stats.avg_duration);
            }
            let logprob_type_names = [
                "Average prob",
                "Average prob (errors)",
                "Average prob (incorrect)",
                "Average prob (stripped)",
                "Average prob (aligned)",
                "Average prob (correct)",
            ];
            for (i, &value) in stats.avg_logprob.iter().enumerate() {
                if value.is_finite() {
                    println!(
                        "  {}: {:.1}% (+- {:.1})",
                        logprob_type_names[i],
                        logprob_to_prob(value),
                        stats.std_logprob[i]
                    );
                }
            }
        }
    }

    fn print_retry_stats(retry_stats: &HashMap<String, (usize, usize)>, model: &str) {
        if let Some(&(total, parsed)) = retry_stats.get(model)
            && total > 0
        {
            println!("  Format retries: {parsed}/{total} parsed");
        }
    }

    fn generate_failed_patched_code(resolved_version: &str, patched_code: &str) -> Option<String> {
        if resolved_version == patched_code {
            None
        } else {
            Some(create_diff(resolved_version, patched_code, 1))
        }
    }

    pub async fn run_test(
        &mut self,
        config: &Config,
        entries: &[TestEntry],
        args: BenchArgs,
    ) -> Result<()> {
        println!("Running statistics test on {} entries", entries.len());

        let context_lines = ContextLines {
            code_context_lines: args.code_context_lines,
            diff_context_lines: args.diff_context_lines,
            patch_context_lines: args.patch_context_lines,
            extra_conflict_lines: 0,
        };

        // Load existing checkpoint
        self.load_checkpoint(&args)?;
        println!(
            "Loaded {} existing results from checkpoint",
            self.results.len()
        );

        let model_names = self.get_all_model_names(config);

        const CAPACITY: usize = 2;
        let (tx, mut rx) = tokio::sync::mpsc::channel(CAPACITY);
        tokio::spawn(async move {
            loop {
                let exit_code;
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .unwrap();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        exit_code = 130;
                        if tx.capacity() < CAPACITY {
                            println!(" Enable verbose streaming...");
                            synthllm::stream_accumulator::enable_verbose_streaming();
                        };
                    }
                    _ = sigterm.recv() => {
                        exit_code = 143;
                    }
                }
                if tx.capacity() == CAPACITY {
                    println!(" Saving checkpoint and exiting...");
                }
                tx.try_send(exit_code)
                    .unwrap_or_else(|_| std::process::exit(exit_code));
            }
        });

        let mut ai_consensus_model_names = std::collections::HashSet::new();
        let mut modified = false;
        for (i, entry) in entries
            .iter()
            .enumerate()
            .take(args.max_entries.unwrap_or(usize::MAX))
        {
            // Skip entries that are already processed
            if self.entry_completed(i, &model_names) {
                continue;
            }

            let processing_msg = format!("Processing entry {} of {}...", i + 1, entries.len());
            log::info!("{}", processing_msg);
            println!("{}", processing_msg);

            // Create conflict from test entry
            let git_diff = match self.git_diffs.get(&entry.patch_commit_hash).cloned() {
                Some(git_diff) => git_diff,
                None => {
                    self.git_diffs.clear();
                    let diff = self.git_show_dirs(
                        &args.git_directories,
                        &entry.patch_commit_hash,
                        args.max_context_size,
                        &context_lines,
                    )?;
                    self.git_diffs
                        .insert(entry.patch_commit_hash.clone(), diff.clone());
                    diff
                }
            };

            let conflict = self.create_conflict_from_entry(
                entry,
                args.create_patch,
                args.patch_context_lines,
            )?;

            let resolver = ConflictResolver::new(
                config,
                git_diff,
                true,
                args.get_cache_path(),
                args.cache_overwrite,
                false,
                // A benchmark scores every candidate: keep all solutions
                // instead of suppressing non-primary ones for a retry.
                ResolutionMode::Interactive,
            )
            // A benchmark measures one model: never let a fallback
            // answer in its place, even if the configuration declares
            // fallbacks.
            .with_fallbacks(false);

            let conflicts = BTreeMap::from([(conflict.file_path.clone(), vec![conflict])]);

            let mut results = Vec::new();
            let resolved_conflicts = resolver.resolve_conflicts(&conflicts, &[]).await;
            let resolved_conflicts = match resolved_conflicts {
                Ok((resolved_conflicts, resolved_errors)) => {
                    assert!(!(resolved_conflicts.is_empty() && resolved_errors.errors.is_empty()));
                    for (model_name, error_count) in resolved_errors.errors.iter() {
                        let test_result = TestResult {
                            entry_index: i,
                            model: model_name.clone(),
                            correct: false,
                            correct_aligned: false,
                            correct_stripped: false,
                            duration: 0.0,
                            input_tokens: None,
                            output_tokens: None,
                            logprob: None,
                            failed_patched_code: None,
                            error: true,
                            patch_commit_hash: entry.patch_commit_hash.clone(),
                            code_commit_hash: entry.code_commit_hash.clone(),
                            format_retries: None,
                            parsed_retries: None,
                        };
                        for _ in 0..*error_count {
                            results.push(test_result.clone());
                        }
                    }
                    for resolved_conflict in resolved_conflicts.iter() {
                        let test_result = TestResult {
                            entry_index: i,
                            model: resolved_conflict.model.clone(),
                            correct: resolved_conflict.resolved_version == entry.patched_code,
                            correct_aligned: self
                                .aligned(&resolved_conflict.resolved_version, &entry.patched_code),
                            correct_stripped: self
                                .stripped(&resolved_conflict.resolved_version, &entry.patched_code),
                            duration: resolved_conflict.duration,
                            input_tokens: resolved_conflict.input_tokens,
                            output_tokens: resolved_conflict.output_tokens,
                            logprob: resolved_conflict.logprob,
                            failed_patched_code: Self::generate_failed_patched_code(
                                &resolved_conflict.resolved_version,
                                &entry.patched_code,
                            ),
                            error: false,
                            patch_commit_hash: entry.patch_commit_hash.clone(),
                            code_commit_hash: entry.code_commit_hash.clone(),
                            format_retries: None,
                            parsed_retries: None,
                        };
                        results.push(test_result);
                    }
                    // A format-retry record is a statistic, not an
                    // evaluation of the model: the accuracy fields are
                    // left empty and the row is skipped by the stats.
                    for (model, attempts) in resolved_errors.model_attempts {
                        results.push(TestResult {
                            entry_index: i,
                            model,
                            correct: false,
                            correct_aligned: false,
                            correct_stripped: false,
                            duration: 0.0,
                            input_tokens: None,
                            output_tokens: None,
                            logprob: None,
                            failed_patched_code: None,
                            error: false,
                            patch_commit_hash: entry.patch_commit_hash.clone(),
                            code_commit_hash: entry.code_commit_hash.clone(),
                            format_retries: Some(attempts.retries),
                            parsed_retries: Some(attempts.parsed_retries),
                        });
                    }
                    resolved_conflicts
                }
                Err(e) => anyhow::bail!("Failed to resolve conflicts: {}", e),
            };

            let deduplicated_conflicts = GitUtils::deduplicate_conflicts_vibe(&resolved_conflicts);

            if model_names.len() > 1 {
                let ai_consensus_model = "AI consensus".to_string();
                let ai_consensus_result = if deduplicated_conflicts.is_empty() {
                    TestResult {
                        entry_index: i,
                        model: ai_consensus_model,
                        correct: false,
                        correct_aligned: false,
                        correct_stripped: false,
                        duration: 0.0,
                        input_tokens: None,
                        output_tokens: None,
                        logprob: None,
                        failed_patched_code: None,
                        error: true,
                        patch_commit_hash: entry.patch_commit_hash.clone(),
                        code_commit_hash: entry.code_commit_hash.clone(),
                        format_retries: None,
                        parsed_retries: None,
                    }
                } else {
                    let first_conflict = &deduplicated_conflicts[0];
                    for dedup_conflict in &first_conflict.deduplicated_conflicts {
                        ai_consensus_model_names
                            .insert((dedup_conflict.endpoint_index, dedup_conflict.model.clone()));
                    }
                    TestResult {
                        entry_index: i,
                        model: ai_consensus_model,
                        correct: first_conflict.resolved_version == entry.patched_code,
                        correct_aligned: self
                            .aligned(&first_conflict.resolved_version, &entry.patched_code),
                        correct_stripped: self
                            .stripped(&first_conflict.resolved_version, &entry.patched_code),
                        duration: first_conflict.duration,
                        input_tokens: first_conflict.input_tokens,
                        output_tokens: first_conflict.output_tokens,
                        logprob: first_conflict.logprob,
                        failed_patched_code: Self::generate_failed_patched_code(
                            &first_conflict.resolved_version,
                            &entry.patched_code,
                        ),
                        error: false,
                        patch_commit_hash: entry.patch_commit_hash.clone(),
                        code_commit_hash: entry.code_commit_hash.clone(),
                        format_retries: None,
                        parsed_retries: None,
                    }
                };
                results.push(ai_consensus_result);
            }

            // A resumed partial entry is reevaluated as a unit: replace
            // all its prior rows, including the consensus row, so that
            // neither accuracy nor retry statistics are counted twice.
            self.replace_entry_results(i, results);
            modified = true;
            if let Ok(exit_code) = rx.try_recv() {
                self.save_checkpoint(&args)?;
                std::process::exit(exit_code);
            }
            // Save checkpoint periodically
            if (i + 1) % args.checkpoint_interval == 0 {
                self.save_checkpoint(&args)?;
                modified = false;
            }
        }

        // Save final checkpoint
        if modified {
            self.save_checkpoint(&args)?;
        }

        let mut sorted_model_names: Vec<_> = ai_consensus_model_names.iter().collect();

        // Verify no duplicate model names with different endpoints
        let mut seen_models = std::collections::HashMap::new();
        for (endpoint, model_name) in &sorted_model_names {
            if let Some(existing_endpoint) = seen_models.get(model_name) {
                if existing_endpoint != endpoint {
                    panic!(
                        "Duplicate model name '{}' found with different endpoints: {} and {}",
                        model_name, existing_endpoint, endpoint
                    );
                }
            } else {
                seen_models.insert(model_name.clone(), *endpoint);
            }
        }

        sorted_model_names.sort_by_key(|a| a.0);
        if !sorted_model_names.is_empty() {
            let ai_consensus_model = sorted_model_names
                .iter()
                .map(|(_, model)| model.as_str())
                .collect::<Vec<_>>()
                .join(" + ");
            println!("AI Consensus: {}", ai_consensus_model);
        }

        Ok(())
    }

    /// Whether every expected model of the entry was already evaluated.
    ///
    /// The models are counted once each: a model that produced several
    /// rows (e.g. one per resolved conflict, or one per error) must not
    /// stand in for a model that never ran. A format-retry record is a
    /// statistic, not an evaluation, so it does not complete an entry.
    fn entry_completed(
        &self,
        entry_index: usize,
        model_names: &std::collections::HashSet<String>,
    ) -> bool {
        let completed: std::collections::HashSet<&str> = self
            .results
            .iter()
            .filter(|r| r.format_retries.is_none() && r.entry_index == entry_index)
            .map(|r| r.model.as_str())
            .collect();
        model_names
            .iter()
            .all(|model| completed.contains(model.as_str()))
    }

    /// Replace every row of an entry with the rows of its new evaluation.
    ///
    /// A resumed partial entry is reevaluated as a unit: keeping the
    /// rows of the interrupted run would count the same model twice and
    /// would double the format-retry statistics.
    fn replace_entry_results(&mut self, entry_index: usize, results: Vec<TestResult>) {
        self.results.retain(|r| r.entry_index != entry_index);
        self.results.extend(results);
    }

    fn git_show_dirs(
        &self,
        dirs: &[String],
        commit_hash: &str,
        max_context_size: u32,
        context_lines: &ContextLines,
    ) -> Result<Option<String>> {
        let mut last_error = None;
        for dir in dirs {
            match GitUtils::extract_diff(commit_hash, max_context_size, Some(dir), context_lines) {
                Ok(diff) => return Ok(diff),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.expect("git_diff not found"))
    }

    fn get_all_model_names(&mut self, config: &Config) -> std::collections::HashSet<String> {
        let mut model_names = std::collections::HashSet::new();
        // Collect all model names from endpoints configuration
        for endpoint in config.get_all_endpoints() {
            match &endpoint.config {
                EndpointTypeConfig::OpenAI { variants, .. }
                | EndpointTypeConfig::Anthropic { variants, .. } => {
                    if let Some(variants) = variants {
                        for variant in variants.iter() {
                            let variant_name = if let Some(variant) = &*variant.name {
                                format!("{} ({})", endpoint.name, variant)
                            } else {
                                endpoint.name.clone()
                            };
                            model_names.insert(variant_name);
                        }
                    } else {
                        // No variants, just the endpoint name
                        model_names.insert(endpoint.name.clone());
                    }
                }
                EndpointTypeConfig::Patchpal { n_beams, .. } => {
                    // For patchpal, we have n_beams variants
                    model_names.insert(endpoint.name.to_string());
                    for y in 1..*n_beams {
                        model_names.insert(format!("{} (#{})", endpoint.name, y));
                    }
                }
            }
        }

        assert!(!model_names.is_empty());

        model_names
    }

    fn stripped(&self, resolved: &str, expected: &str) -> bool {
        self.__stripped(resolved) == self.__stripped(expected)
    }

    fn __stripped(&self, s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join("")
    }

    fn aligned(&self, resolved: &str, expected: &str) -> bool {
        self.__aligned(resolved) == self.__aligned(expected)
    }

    fn __aligned(&self, s: &str) -> String {
        s.lines()
            .filter(|line| line.chars().any(|c| !c.is_whitespace()))
            .map(|line| {
                let mut result = String::new();
                let mut seen_non_whitespace = false;
                let mut last_was_whitespace = false;
                for c in line.chars() {
                    if c.is_whitespace() {
                        if !seen_non_whitespace {
                            result.push(c);
                        } else {
                            last_was_whitespace = true;
                        }
                    } else {
                        if last_was_whitespace {
                            result.push(' ');
                        }
                        result.push(c);
                        seen_non_whitespace = true;
                    }
                }
                result
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn create_conflict_from_entry(
        &self,
        entry: &TestEntry,
        create_patch: bool,
        patch_context_lines: u32,
    ) -> Result<Conflict> {
        let mut base_lines = Vec::new();
        let mut remote_lines = Vec::new();
        let mut nr_head_context_lines = 0;
        let mut found_first_change = false;
        let mut line_count = 0;
        for line in entry.patch.split_inclusive('\n') {
            if self.line_number_re.is_match(line) {
                continue;
            }
            if let Some(line) = line.strip_prefix('+') {
                remote_lines.push(line.to_string());
                if !found_first_change {
                    nr_head_context_lines = line_count;
                    found_first_change = true;
                }
                line_count = 0;
                continue;
            } else if let Some(line) = line.strip_prefix('-') {
                base_lines.push(line.to_string());
                if !found_first_change {
                    nr_head_context_lines = line_count;
                    found_first_change = true;
                }
                line_count = 0;
                continue;
            } else if let Some(line) = line.strip_prefix(' ') {
                base_lines.push(line.to_string());
                remote_lines.push(line.to_string());
                line_count += 1;
                continue;
            }
            panic!("malformed patch: {:?}", entry.patch);
        }
        let nr_tail_context_lines = line_count;
        let patch = if create_patch {
            create_diff(
                &base_lines.join(""),
                &remote_lines.join(""),
                patch_context_lines,
            )
        } else {
            entry.patch.clone()
        };
        Ok(Conflict {
            file_path: entry.filename.clone(),
            conflict_code: entry.code.clone(),
            conflict_patch: patch,
            nr_head_context_lines,
            nr_tail_context_lines,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bench_args() -> BenchArgs {
        use clap::Parser;
        BenchArgs::parse_from([
            "bench",
            "-d",
            "test.csv",
            "-k",
            "checkpoint.csv",
            "--git-dirs",
            "/",
        ])
    }

    #[test]
    fn test_entry_completed_requires_distinct_expected_models() {
        let mut bench = Bench::new();
        let model_names = std::collections::HashSet::from([
            "primary (variant)".to_string(),
            "second (#1)".to_string(),
        ]);
        let result = |entry_index, model: &str, error: bool| TestResult {
            entry_index,
            model: model.to_string(),
            correct: !error,
            correct_aligned: !error,
            correct_stripped: !error,
            duration: 0.0,
            input_tokens: None,
            output_tokens: None,
            logprob: None,
            failed_patched_code: None,
            error,
            patch_commit_hash: "abc123".to_string(),
            code_commit_hash: "def456^".to_string(),
            format_retries: None,
            parsed_retries: None,
        };

        // Two rows of the same model are one model: they must not stand
        // in for the model that never ran.
        bench.results.push(result(0, "primary (variant)", true));
        bench.results.push(result(0, "primary (variant)", true));
        assert!(!bench.entry_completed(0, &model_names));

        // Rows of another entry, or of a model that is not expected
        // (e.g. a fallback), do not complete this entry either.
        bench.results.push(result(0, "fallback", false));
        bench.results.push(result(1, "second (#1)", false));
        assert!(!bench.entry_completed(0, &model_names));

        // A retry statistic is not an evaluated result.
        bench.results.push(TestResult {
            format_retries: Some(1),
            parsed_retries: Some(0),
            ..result(0, "second (#1)", false)
        });
        assert!(!bench.entry_completed(0, &model_names));

        // An error row is an evaluation: the model ran and failed.
        bench.results.push(result(0, "second (#1)", true));
        assert!(bench.entry_completed(0, &model_names));
    }

    #[test]
    fn test_replace_entry_results_drops_the_interrupted_run() {
        let mut bench = Bench::new();
        let result = |entry_index, model: &str, format_retries: Option<usize>| TestResult {
            entry_index,
            model: model.to_string(),
            correct: format_retries.is_none(),
            correct_aligned: format_retries.is_none(),
            correct_stripped: format_retries.is_none(),
            duration: 0.0,
            input_tokens: None,
            output_tokens: None,
            logprob: None,
            failed_patched_code: None,
            error: false,
            patch_commit_hash: "abc123".to_string(),
            code_commit_hash: "def456^".to_string(),
            format_retries,
            parsed_retries: format_retries.map(|_| 1),
        };
        // The interrupted run of entry 0 left a row and a retry record.
        bench.results.push(result(0, "m", None));
        bench.results.push(result(0, "m", Some(1)));
        // Entry 1 is untouched by the replacement.
        bench.results.push(result(1, "m", None));

        bench.replace_entry_results(0, vec![result(0, "m", None), result(0, "m", Some(2))]);
        let mut rows: Vec<_> = bench
            .results
            .iter()
            .map(|r| (r.entry_index, r.format_retries))
            .collect();
        rows.sort();
        assert_eq!(rows, [(0, None), (0, Some(2)), (1, None)]);
    }

    #[test]
    fn test_format_retry_rows_are_not_accuracy_results() {
        let mut bench = Bench::new();
        let result = |model: &str, format_retries: Option<usize>| TestResult {
            entry_index: 0,
            model: model.to_string(),
            correct: format_retries.is_none(),
            correct_aligned: format_retries.is_none(),
            correct_stripped: format_retries.is_none(),
            duration: 0.0,
            input_tokens: None,
            output_tokens: None,
            logprob: None,
            failed_patched_code: None,
            error: false,
            patch_commit_hash: "abc123".to_string(),
            code_commit_hash: "def456^".to_string(),
            format_retries,
            parsed_retries: format_retries.map(|_| 1),
        };
        bench.results.push(result("m", None));
        // A format-retry record of the same model: it must not count as
        // a second attempt, nor as a second correct answer.
        bench.results.push(result("m", Some(2)));
        bench.calculate_stats(&bench_args());
        let stats = &bench.model_stats["m"];
        assert_eq!(stats.total, 1);
        assert_eq!(stats.correct, 1);
        // The retry statistic is aggregated separately from the accuracy
        // stats so it can print in the model's block.
        assert_eq!(bench.retry_stats["m"], (2, 1));
    }

    /// Round-trip through the same csv Writer/Reader used by
    /// save_checkpoint/load_checkpoint.
    #[test]
    fn test_result_csv_roundtrip() {
        let results = vec![
            TestResult {
                entry_index: 0,
                model: "test_model".to_string(),
                correct: true,
                correct_aligned: true,
                correct_stripped: true,
                duration: 0.0,
                input_tokens: None,
                output_tokens: None,
                logprob: None,
                failed_patched_code: None,
                error: false,
                patch_commit_hash: "abc123".to_string(),
                code_commit_hash: "def456^".to_string(),
                format_retries: None,
                parsed_retries: None,
            },
            TestResult {
                entry_index: 42,
                model: "endpoint (variant|#1, $2)".to_string(),
                correct: false,
                correct_aligned: false,
                correct_stripped: true,
                duration: 12.345,
                input_tokens: Some(5329),
                output_tokens: Some(1273),
                logprob: Some(-0.123456789),
                failed_patched_code: Some(
                    "@@ -1,2 +1,2 @@\n-\tfoo(a, \"b\");\n+\tbar(a, 'c');\n \n".to_string(),
                ),
                error: false,
                patch_commit_hash: "0123456789abcdef".to_string(),
                code_commit_hash: "fedcba9876543210^".to_string(),
                format_retries: None,
                parsed_retries: None,
            },
            // A format-retry record: a statistic, not an evaluation.
            TestResult {
                entry_index: 42,
                model: "endpoint (variant|#1, $2)".to_string(),
                patch_commit_hash: "0123456789abcdef".to_string(),
                code_commit_hash: "fedcba9876543210^".to_string(),
                format_retries: Some(3),
                parsed_retries: Some(2),
                correct: false,
                correct_aligned: false,
                correct_stripped: false,
                duration: 0.0,
                input_tokens: None,
                output_tokens: None,
                logprob: None,
                failed_patched_code: None,
                error: false,
            },
        ];

        let mut writer = csv::Writer::from_writer(Vec::new());
        for result in &results {
            writer.serialize(result).unwrap();
        }
        let data = writer.into_inner().unwrap();

        let mut reader = csv::Reader::from_reader(data.as_slice());
        let deserialized: Vec<TestResult> = reader.deserialize().collect::<Result<_, _>>().unwrap();

        assert_eq!(results, deserialized);
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
