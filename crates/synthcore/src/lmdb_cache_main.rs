// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2026  Red Hat, Inc.

use anyhow::{Context, Result};
use lmdb::Cursor;
use lmdb::Transaction;
use std::path::Path;
use synthllm::lmdb_cache::{ApiCache, LmdbCacheImpl};

/// Create an `LmdbCacheImpl` backed by the api cache database.
pub fn create_from_path(path: &str, overwrite: bool) -> Result<LmdbCacheImpl> {
    <LmdbCacheImpl as ApiCache>::create_from_path(path, overwrite)
}

/// Open the environment containing the given path read-only and
/// copy every database from it into `cache`.
pub fn import_into(cache: &LmdbCacheImpl, import_path: &str) -> Result<()> {
    let expanded = shellexpand::full(import_path)?;
    let import_dir = Path::new(expanded.as_ref());
    if !import_dir.exists() {
        return Err(anyhow::anyhow!(
            "Import path does not exist: {}",
            import_path
        ));
    }

    let import_env = LmdbCacheImpl::create_env_internal(expanded.as_ref(), true)
        .context("open import lmdb env")?;

    for &db_name in LmdbCacheImpl::DB_NAMES {
        let import_db = match import_env.open_db(Some(db_name)) {
            Ok(db) => db,
            Err(e) => {
                log::warn!("Database {} not found in import cache: {}", db_name, e);
                continue;
            }
        };

        let current_db = cache
            .lmdb_env
            .create_db(Some(db_name), lmdb::DatabaseFlags::empty())
            .context(format!("Failed to open/create current db: {}", db_name))?;

        let mut current_txn = cache
            .lmdb_env
            .begin_rw_txn()
            .context("begin rw txn on current env")?;

        let import_txn = import_env
            .begin_ro_txn()
            .context("begin ro txn on import env")?;

        {
            let mut cursor = import_txn
                .open_ro_cursor(import_db)
                .context("open ro cursor")?;
            for (key, value) in cursor.iter() {
                current_txn
                    .put(current_db, &key, &value, lmdb::WriteFlags::empty())
                    .context("write kv to current db")?;
            }
        }

        current_txn.commit().context("commit current txn")?;
    }

    Ok(())
}

// Local Variables:
// rust-format-on-save: t
// End:
