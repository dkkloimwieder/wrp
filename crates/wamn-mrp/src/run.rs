//! Planning stages that combine database access with optional snapshot retention.

use std::fs::{self, File};
use std::io::{self, BufWriter};

use sqlx::PgPool;

use crate::{Error, Extracted, RunHandle, control, error, extract, snapshot_file};

/// Extracts inputs, optionally writes a local snapshot, and records its metadata.
///
/// Accepts a local path or a literal absolute `file:///` URI. For other storage,
/// the caller can use [extract()], [snapshot_file::write] and [crate::update_after_extract].
///
/// # Errors
///
/// Propagates extraction and ledger errors. Returns a snapshot I/O error for
/// unsupported destinations, existing files or failed writes. The caller
/// should finish the run with [crate::fail] on error.
pub async fn extract_for_run(pool: &PgPool, run: &RunHandle) -> Result<Extracted, Error> {
    let options = run.options();
    let extracted = extract(pool, &options.extract).await?;
    let mut created = None;
    let result = control::record_snapshot(pool, run, &extracted, || {
        let Some(uri) = &options.snapshot_uri else {
            return Ok(());
        };
        let path = match uri.strip_prefix("file://") {
            Some(path) if path.starts_with('/') => path,
            None if !uri.contains("://") => uri,
            _ => {
                return Err(error::snapshot_io(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "snapshot destination must be a local path or absolute file URI",
                )));
            }
        };
        let file = File::create_new(path).map_err(error::snapshot_io)?;
        created = Some(path);
        snapshot_file::write(BufWriter::new(file), &extracted)
    })
    .await;
    if result.is_err()
        && let Some(path) = created
    {
        fs::remove_file(path).map_err(error::snapshot_io)?;
    }
    result?;
    Ok(extracted)
}
