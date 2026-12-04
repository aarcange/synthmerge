// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2025  Red Hat, Inc.

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use synthllm::config::Config;
use synthllm::logger::log_init;
use synthmerge::bench::Bench;
use synthmerge::bench_args::BenchArgs;

#[tokio::main]
async fn main() -> Result<()> {
    log_init();
    let args = BenchArgs::parse();

    // Load configuration
    let config_path = shellexpand::full(&args.config_path)?;
    let config_path = std::path::Path::new(config_path.as_ref());
    let config = Config::load(config_path)?;

    // Load test database
    let db_path = shellexpand::full(&args.test_data_path)
        .with_context(|| format!("Failed to expand test data path: {}", args.test_data_path))?;
    let db_path = db_path.as_ref();
    let entries = Bench::load_database(db_path)
        .with_context(|| format!("Failed to load test data from: {}", db_path))?;

    println!("Loaded {} test entries", entries.len());

    // Create statistics test
    let mut test = Bench::new();

    // Run test
    test.run_test(&config, &entries, args).await?;

    Ok(())
}

// Local Variables:
// rust-format-on-save: t
// End:
